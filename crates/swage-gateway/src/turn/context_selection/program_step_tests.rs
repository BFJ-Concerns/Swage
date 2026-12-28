use swage_core::{FinishReason, StreamChunk};
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::NewThread;
use swage_storage::store::{
    AuditStore, ContextSnapshotStore, SessionStore, ThreadStore, TopicStore, TurnStore,
};
use tokio::sync::{Mutex, mpsc};

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{
    CapturingMultiRoundProvider, MultiRoundMockProvider, echo_tool, provider_witness_chunks,
    spawn_rejecting_capture_endpoint,
};
use crate::turn::{TurnInput, process_turn};
use crate::websocket::ServerEvent;

/// The real coordinator resolves the shipped part and its topic variant,
/// then records both resolution and execution failures as kernel fallback.
#[tokio::test(flavor = "multi_thread")]
async fn shipped_context_program_serves_turns_and_topic_variants_with_recorded_fallback() {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let state = AppState::new_with_config_root(
        storage.clone() as Arc<dyn swage_storage::store::Storage>,
        storage.clone() as Arc<dyn TopicStore>,
        Arc::new(MultiRoundMockProvider::new(vec![
            provider_witness_chunks();
            5
        ])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    crate::shipped_plugins::regenerate(root.path())
        .await
        .unwrap();
    let packages = crate::shipped_plugins::root(root.path());
    let names = ["context-program", "succession-summariser"];
    state.plugins.install_shipped(&packages, &names, &[]).await;
    let summary = state.plugins.summary("context-program");
    assert!(
        summary.is_some(),
        "startup must install the shipped context program"
    );
    let summary = summary.unwrap();
    assert_eq!(
        summary.provenance,
        swage_protocol::client::plugin::PluginProvenance::Shipped
    );
    assert!(summary.enabled_for_install);
    assert!(
        state
            .plugins
            .install_shipped(&packages, &names, &[])
            .await
            .is_empty()
    );
    assert_eq!(
        state.plugins.summary("context-program").unwrap().revision,
        1
    );
    state.turn_graph.load().await.unwrap();
    let alternate = root.path().join("alternate");
    std::fs::create_dir_all(&alternate).unwrap();
    std::fs::write(alternate.join("plugin.toml"),
        "name = \"alternate-context\"\nversion = \"1\"\ndescription = \"Composes context.\"\nscript = \"plugin.js\"\ngrants = [\"context\"]\nvariant_of = [\"slot.context_program\"]\n[[provides.slots]]\nname = \"context_program\"\n").unwrap();
    std::fs::write(
        alternate.join("plugin.js"),
        r#"swage.provide.slot("context_program", ({ elements }) => ({ messages: [
            ...elements.flatMap((element) => element.rendered_messages),
            { role: "user", content: "written by the alternate" },
        ] }));"#,
    )
    .unwrap();
    state.plugins.install(&alternate, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("alternate-context", Some(topic.id), true, None)
        .await
        .unwrap();
    let agent = ScopeLocation::General.agent_dir(root.path(), "gateway");
    std::fs::create_dir_all(&agent).unwrap();
    for (mode, served, reason) in [
        ("shipped", "plugin context-program", None),
        // On trial, either one drawn is shown by the location alone.
        ("named", "the plugin serving slot.context_program", None),
        ("variant", "the plugin serving slot.context_program", None),
        ("disabled", "builtin", Some("context-program")),
        ("throws", "builtin", Some("composition broke")),
    ] {
        let on_trial = matches!(mode, "named" | "variant");
        state
            .plugins
            .set_enablement("alternate-context", Some(topic.id), on_trial, None)
            .await
            .unwrap();
        let drawn = if mode == "variant" {
            "alternate-context"
        } else {
            "context-program"
        };
        if on_trial {
            std::fs::write(agent.join("config.toml"),
                format!("[experimentation.locations.\"slot.context_program\"]\nforced_variant = \"{drawn}\"\n")).unwrap();
        } else {
            std::fs::write(agent.join("config.toml"), "").unwrap();
        }
        if mode == "disabled" {
            state
                .plugins
                .set_enablement("context-program", None, false, None)
                .await
                .unwrap();
        }
        if mode == "throws" {
            state
                .plugins
                .set_enablement("context-program", None, true, None)
                .await
                .unwrap();
            let replacement = root.path().join("broken");
            std::fs::create_dir_all(&replacement).unwrap();
            std::fs::copy(
                packages.join("context-program/plugin.toml"),
                replacement.join("plugin.toml"),
            )
            .unwrap();
            std::fs::write(replacement.join("plugin.js"),
                "swage.provide.slot('context_program', () => { throw new Error('composition broke'); });").unwrap();
            state
                .plugins
                .install(&replacement, &[], None)
                .await
                .unwrap();
        }
        // Fresh sessions avoid a prior session's recorded variant choice.
        let session = storage.create_session(new_session(topic.id)).await.unwrap();
        ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: session.agent_id.clone(),
            },
        )
        .await
        .unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        process_turn(
            &state,
            session.id,
            None,
            TurnInput::from("Hello"),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .unwrap();
        let thread = storage.list_by_session(session.id).await.unwrap()[0].id;
        let turn = storage.list_turns_by_thread(thread).await.unwrap()[0].id;
        let report: serde_json::Value =
            serde_json::from_str(&storage.get_snapshot(turn).await.unwrap().unwrap()).unwrap();
        let slot = &report["turn_graph"]["context_program"];
        assert_eq!(slot["served"], served, "{mode}: {slot}");
        match reason {
            Some(reason) => assert!(
                slot["fallback"]
                    .as_str()
                    .is_some_and(|s| s.contains(reason)),
                "{mode}: {slot}"
            ),
            None => assert!(slot["fallback"].is_null(), "{mode}: {slot}"),
        }
        assert!(
            report["elements"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["name"] == "history")
        );
        let draws = storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                session_id: Some(session.id),
                entity_id: Some("slot.context_program".into()),
                event_kind: Some("variant_selected".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(draws.len(), 1, "the slot draw is recorded for {mode}");
        assert_eq!(draws[0].metadata["variant"], drawn, "{mode}");
        if on_trial {
            let written = report["elements"]
                .as_array()
                .unwrap()
                .iter()
                .find(|element| element["full_text"] == "written by the alternate");
            assert_eq!(written.is_some(), mode == "variant", "{mode}: {report}");
            // The graph's own filler is what was chosen, not what was drawn.
            let mut shown = report.clone();
            shown["turn_graph"]["context_program"]["filler"] = serde_json::Value::Null;
            for name in ["alternate-context", "plugin context-program"] {
                assert!(!shown.to_string().contains(name), "{mode}: {shown}");
            }
        }
    }
}

/// A step after context assembly hands the model call the messages it
/// returns, and the visit is recorded under the captured revision.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_after_context_assembly_edits_what_the_model_call_receives() {
    use swage_protocol::client::turn_graph::{
        RevisionActivation, StepFiller, StepPosition, TurnGraph, TurnSlot, TurnStep,
    };
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let (provider, captured_requests) =
        CapturingMultiRoundProvider::new(vec![provider_witness_chunks()]);
    let state = AppState::new_with_config_root(
        storage.clone() as Arc<dyn swage_storage::store::Storage>,
        storage.clone() as Arc<dyn TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    let plugin = root.path().join("context-steps");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.toml"),
        "name = \"context-steps\"\nversion = \"1\"\ndescription = \"Adds a note before the model call.\"\nscript = \"plugin.js\"\n[[provides.slots]]\nname = \"add_note\"\n[[provides.slots]]\nname = \"pass_messages\"\n",
    )
    .unwrap();
    std::fs::write(
        plugin.join("plugin.js"),
        r#"swage.provide.slot("pass_messages", ({ messages }) => ({ messages }));
        swage.provide.slot("add_note", ({ messages }) => ({
            messages: [...messages, { role: "user", content: "note added after assembly" }]
        }));"#,
    )
    .unwrap();
    state.plugins.install(&plugin, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("context-steps", None, true, None)
        .await
        .unwrap();
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    let body = graph
        .steps
        .iter()
        .position(|step| step.slot == TurnSlot::ContextProgram)
        .unwrap();
    for id in ["add_note", "pass_messages"] {
        graph.steps.insert(
            body + 1,
            TurnStep {
                id: id.into(),
                slot: TurnSlot::ContextProgram,
                position: StepPosition::After,
                filler: StepFiller::Plugin {
                    name: "context-steps".into(),
                },
                placed_by: None,
            },
        );
    }
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{:?}",
        revision.failure
    );

    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session.id,
        None,
        TurnInput::from("Hello"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();

    let requests = captured_requests.lock().unwrap().clone();
    let last = requests[0].messages.last().expect("a message");
    assert_eq!(last.role(), swage_core::Role::User);
    assert!(
        serde_json::to_string(last)
            .unwrap()
            .contains("note added after assembly"),
        "{last:?}"
    );
    let steps: Vec<_> = storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.event_kind == "turn_graph_step")
        .collect();
    assert_eq!(steps.len(), 2, "{steps:?}");
    for step in &steps {
        assert_eq!(step.metadata["site"], "context_program");
        assert_eq!(step.metadata["revision"], revision.revision);
        assert_eq!(step.metadata["outcome"], "completed");
    }
    let turn_id = serde_json::from_value(steps[0].metadata["turn_id"].clone()).unwrap();
    let changes = crate::turn::changes::turn_changes(&state, turn_id, &[], false)
        .await
        .unwrap();
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(changes[0].step.as_deref(), Some("add_note"));
    assert_eq!(changes[0].before, serde_json::json!({"messages": []}));
}

/// A step before context assembly drops one element and writes another:
/// the model call receives the written one, the assembly report declares
/// the dropped one as the step's choice, and the visit is recorded with the
/// elements the step was given.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_before_context_assembly_edits_the_elements_the_program_composes() {
    use swage_protocol::client::turn_graph::{
        RevisionActivation, StepFiller, StepPosition, TurnGraph, TurnSlot, TurnStep,
    };
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let (provider, captured_requests) =
        CapturingMultiRoundProvider::new(vec![provider_witness_chunks()]);
    let state = AppState::new_with_config_root(
        storage.clone() as Arc<dyn swage_storage::store::Storage>,
        storage.clone() as Arc<dyn TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    let plugin = root.path().join("element-steps");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.toml"),
        "name = \"element-steps\"\nversion = \"1\"\ndescription = \"Trims the context.\"\nscript = \"plugin.js\"\n[[provides.slots]]\nname = \"trim\"\n",
    )
    .unwrap();
    std::fs::write(
        plugin.join("plugin.js"),
        r#"swage.provide.slot("trim", (input) => {
            const dropped = input.elements.find(
                (element) => element.name !== "history" && element.rendered_messages.length > 0
            );
            const elements = input.elements.filter((element) => element !== dropped);
            elements.push({
                name: "brief-note",
                priority: 0,
                rendered_messages: [{ role: "user", content: "note added before assembly" }],
            });
            return { ...input, elements };
        });"#,
    )
    .unwrap();
    state.plugins.install(&plugin, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("element-steps", None, true, None)
        .await
        .unwrap();
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    let body = graph
        .steps
        .iter()
        .position(|step| step.slot == TurnSlot::ContextProgram)
        .unwrap();
    graph.steps.insert(
        body,
        TurnStep {
            id: "trim".into(),
            slot: TurnSlot::ContextProgram,
            position: StepPosition::Before,
            filler: StepFiller::Plugin {
                name: "element-steps".into(),
            },
            placed_by: None,
        },
    );
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{:?}",
        revision.failure
    );

    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session.id,
        None,
        TurnInput::from("Hello"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();

    let requests = captured_requests.lock().unwrap().clone();
    assert!(
        serde_json::to_string(&requests[0].messages)
            .unwrap()
            .contains("note added before assembly"),
        "{:?}",
        requests[0].messages
    );
    let mut report = None;
    while let Ok(event) = rx.try_recv() {
        if let ServerEvent::ContextAssembled {
            report: assembled, ..
        } = event
        {
            report = Some(assembled);
        }
    }
    let report = report.expect("the assembly report");
    assert!(
        report
            .elements
            .iter()
            .any(|element| element.name == "brief-note"),
        "{:?}",
        report.elements
    );
    assert_eq!(report.declared_omissions.len(), 1, "{report:?}");
    let dropped = &report.declared_omissions[0].element;
    assert_ne!(dropped, "history");
    assert!(
        report
            .elements
            .iter()
            .all(|element| &element.name != dropped),
        "{report:?}"
    );

    let steps: Vec<_> = storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.event_kind == "turn_graph_step")
        .collect();
    assert_eq!(steps.len(), 1, "{steps:?}");
    assert_eq!(steps[0].metadata["site"], "context_program");
    assert_eq!(steps[0].metadata["step"]["id"], "trim");
    assert_eq!(steps[0].metadata["revision"], revision.revision);
    assert_eq!(steps[0].metadata["outcome"], "completed");
    let given = steps[0].metadata["input"]["elements"]
        .as_array()
        .expect("the elements the step was given");
    assert!(given.iter().any(|element| &element["name"] == dropped));
    assert!(given.iter().all(|element| element["name"] != "brief-note"));
}

/// A plugin step reads a secret its serving revision is granted, as a slot
/// body does, and the delivery is recorded; a declared secret it holds no
/// grant for is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_before_the_model_call_reads_a_granted_secret() {
    use axum::body::Body;
    use axum::http::Request;
    use swage_protocol::client::turn_graph::{
        RevisionActivation, StepFiller, StepPosition, TurnGraph, TurnSlot, TurnStep,
    };
    use tower::ServiceExt;

    const MATERIAL: &str = "test-only probe credential";
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let (provider, captured_requests) =
        CapturingMultiRoundProvider::new(vec![provider_witness_chunks()]);
    let state = AppState::new_with_config_root(
        storage.clone() as Arc<dyn swage_storage::store::Storage>,
        storage.clone() as Arc<dyn TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    let plugin = root.path().join("secret-steps");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.toml"),
        r#"
        name = "secret-steps"
        version = "1"
        description = "Reads a credential before the model call."
        script = "plugin.js"
        [[secrets]]
        name = "probe_key"
        description = "Probe credential."
        [[secrets]]
        name = "ungranted_key"
        description = "A credential nobody granted."
        [[provides.slots]]
        name = "secret_probe"
    "#,
    )
    .unwrap();
    std::fs::write(
        plugin.join("plugin.js"),
        r#"swage.provide.slot("secret_probe", async ({ messages }) => {
            const key = await swage.readSecret("probe_key");
            let refused = "none";
            try {
                await swage.readSecret("ungranted_key");
            } catch (error) {
                refused = error.name;
            }
            const note = `read ${key.length} characters; ungranted: ${refused}`;
            return { messages: [...messages, { role: "user", content: note }] };
        });"#,
    )
    .unwrap();
    state.plugins.install(&plugin, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("secret-steps", None, true, None)
        .await
        .unwrap();

    let router = crate::server::build_router(state.clone());
    let call = |method: &'static str, path: &'static str, body: serde_json::Value| {
        let router = router.clone();
        async move {
            let response = router
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header("content-type", "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 64_000)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert!(status.is_success(), "{path}: {status} {body}");
            body
        }
    };
    let held_path = root.path().join("probe-material");
    std::fs::write(&held_path, MATERIAL).unwrap();
    let held = call(
        "POST",
        "/api/secrets",
        serde_json::json!({
            "name": "Probe key", "material_kind": "plugin_secret", "owner_kind": "operator",
            "scope_kind": "plugin", "scope_id": "secret-steps",
            "backend_kind": "file", "external_reference": held_path,
        }),
    )
    .await;
    call(
        "PUT",
        "/api/plugins/secret-steps/secret-bindings",
        serde_json::json!({
            "action": "grant", "revision": 1, "name": "probe_key", "secret_id": held["id"],
        }),
    )
    .await;
    state.plugins.load().await.unwrap();

    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    let body = graph
        .steps
        .iter()
        .position(|step| step.slot == TurnSlot::ModelCall)
        .unwrap();
    graph.steps.insert(
        body,
        TurnStep {
            id: "secret_probe".into(),
            slot: TurnSlot::ModelCall,
            position: StepPosition::Before,
            filler: StepFiller::Plugin {
                name: "secret-steps".into(),
            },
            placed_by: None,
        },
    );
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{:?}",
        revision.failure
    );

    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session.id,
        None,
        TurnInput::from("Hello"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();

    let requests = captured_requests.lock().unwrap().clone();
    let last = requests[0].messages.last().expect("a message");
    assert_eq!(
        last.text_content(),
        format!(
            "read {} characters; ungranted: HostCapabilityError",
            MATERIAL.len()
        )
    );
    let events = storage.list_audit_events().await.unwrap();
    let step: Vec<_> = events
        .iter()
        .filter(|event| event.event_kind == "turn_graph_step")
        .collect();
    assert_eq!(step.len(), 1, "{step:?}");
    assert_eq!(step[0].metadata["site"], "model_call");
    assert_eq!(step[0].metadata["outcome"], "completed", "{:?}", step[0]);
    let deliveries: Vec<_> = events
        .iter()
        .filter(|event| event.event_kind == "secret_delivered")
        .collect();
    assert_eq!(deliveries.len(), 1, "{deliveries:?}");
    assert_eq!(deliveries[0].entity_id, "secret-steps");
    assert_eq!(deliveries[0].metadata["declared_name"], "probe_key");
    assert_eq!(deliveries[0].metadata["secret_id"], held["id"]);
    assert!(
        events
            .iter()
            .all(|event| !event.metadata.to_string().contains(MATERIAL)),
        "the credential stays out of the record"
    );
}

/// A step after the model call edits the reply the turn shows and stores,
/// and its visit records the reply as the model gave it.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_after_the_model_call_edits_the_reply_the_turn_keeps() {
    use swage_protocol::client::turn_graph::{
        RevisionActivation, StepFiller, StepPosition, TurnGraph, TurnSlot, TurnStep,
    };
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let (provider, _captured_requests) =
        CapturingMultiRoundProvider::new(vec![provider_witness_chunks()]);
    let state = AppState::new_with_config_root(
        storage.clone() as Arc<dyn swage_storage::store::Storage>,
        storage.clone() as Arc<dyn TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    let plugin = root.path().join("reply-steps");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.toml"),
        "name = \"reply-steps\"\nversion = \"1\"\ndescription = \"Marks the reply as checked.\"\nscript = \"plugin.js\"\n[[provides.slots]]\nname = \"mark_checked\"\n",
    )
    .unwrap();
    std::fs::write(
        plugin.join("plugin.js"),
        r#"swage.provide.slot("mark_checked", (reply) => ({ ...reply, text: reply.text + " (checked)" }));"#,
    )
    .unwrap();
    state.plugins.install(&plugin, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("reply-steps", None, true, None)
        .await
        .unwrap();
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    let body = graph
        .steps
        .iter()
        .position(|step| step.slot == TurnSlot::ModelCall)
        .unwrap();
    graph.steps.insert(
        body + 1,
        TurnStep {
            id: "mark_checked".into(),
            slot: TurnSlot::ModelCall,
            position: StepPosition::After,
            filler: StepFiller::Plugin {
                name: "reply-steps".into(),
            },
            placed_by: None,
        },
    );
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{:?}",
        revision.failure
    );

    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session.id,
        None,
        TurnInput::from("Hello"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();

    let thread = storage.list_by_session(session.id).await.unwrap()[0].clone();
    let turns = storage.list_turns_by_thread(thread.id).await.unwrap();
    assert_eq!(
        turns[0].assistant_response.as_deref(),
        Some("answer (checked)")
    );
    let steps: Vec<_> = storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.event_kind == "turn_graph_step")
        .collect();
    assert_eq!(steps.len(), 1, "{steps:?}");
    assert_eq!(steps[0].metadata["site"], "model_call");
    assert_eq!(steps[0].metadata["revision"], revision.revision);
    assert_eq!(steps[0].metadata["outcome"], "completed");
    assert_eq!(steps[0].metadata["input"]["text"], "answer");
}

/// A step after the model call is handed the reply with each registered
/// secret value masked, as the person and the record see it.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_after_the_model_call_is_handed_the_reply_masked() {
    use swage_protocol::client::turn_graph::{
        RevisionActivation, StepFiller, StepPosition, TurnGraph, TurnSlot, TurnStep,
    };
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let (provider, _captured_requests) =
        CapturingMultiRoundProvider::new(vec![provider_witness_chunks()]);
    let state = AppState::new_with_config_root(
        storage.clone() as Arc<dyn swage_storage::store::Storage>,
        storage.clone() as Arc<dyn TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    let plugin = root.path().join("reply-steps");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.toml"),
        "name = \"reply-steps\"\nversion = \"1\"\ndescription = \"Marks the reply as checked.\"\nscript = \"plugin.js\"\n[[provides.slots]]\nname = \"mark_checked\"\n",
    )
    .unwrap();
    std::fs::write(
        plugin.join("plugin.js"),
        r#"swage.provide.slot("mark_checked", (reply) => ({ ...reply, text: reply.text.includes("answer") ? "saw the value" : "saw it masked" }));"#,
    )
    .unwrap();
    unsafe { std::env::set_var("SWAGE_MODEL_CALL_STEP_SECRET_TEST", "answer") };
    state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "Reply step key".into(),
            material_kind: "provider_key".into(),
            owner_kind: "service".into(),
            backend_kind: "env".into(),
            scope_kind: "gateway".into(),
            scope_id: None,
            metadata: None,
            value: None,
            external_reference: Some("SWAGE_MODEL_CALL_STEP_SECRET_TEST".into()),
            details: Default::default(),
        })
        .await
        .unwrap();
    state.plugins.install(&plugin, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("reply-steps", None, true, None)
        .await
        .unwrap();
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    let body = graph
        .steps
        .iter()
        .position(|step| step.slot == TurnSlot::ModelCall)
        .unwrap();
    graph.steps.insert(
        body + 1,
        TurnStep {
            id: "mark_checked".into(),
            slot: TurnSlot::ModelCall,
            position: StepPosition::After,
            filler: StepFiller::Plugin {
                name: "reply-steps".into(),
            },
            placed_by: None,
        },
    );
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{:?}",
        revision.failure
    );

    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session.id,
        None,
        TurnInput::from("Hello"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();

    let thread = storage.list_by_session(session.id).await.unwrap()[0].clone();
    let turns = storage.list_turns_by_thread(thread.id).await.unwrap();
    assert_eq!(
        turns[0].assistant_response.as_deref(),
        Some("saw it masked")
    );
}

/// A step before the model call is handed each round's messages with
/// registered secret values masked.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_before_the_model_call_is_handed_the_rounds_messages_masked() {
    use swage_protocol::client::turn_graph::{
        RevisionActivation, StepFiller, StepPosition, TurnGraph, TurnSlot, TurnStep,
    };
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let (provider, captured_requests) = CapturingMultiRoundProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "echo-1".into(),
                name: "echo".into(),
                arguments: serde_json::json!({"text": "probe-HUSH"}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        provider_witness_chunks(),
    ]);
    let state = AppState::new_with_config_root(
        storage.clone() as Arc<dyn swage_storage::store::Storage>,
        storage.clone() as Arc<dyn TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(echo_tool()) as Arc<dyn crate::tool::Tool>
        ]),
        None,
        root.path().to_owned(),
    );
    let plugin = root.path().join("request-steps");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.toml"),
        "name = \"request-steps\"\nversion = \"1\"\ndescription = \"Reminds the model of the brief.\"\nscript = \"plugin.js\"\n[[provides.slots]]\nname = \"remind\"\n",
    )
    .unwrap();
    std::fs::write(
        plugin.join("plugin.js"),
        r#"swage.provide.slot("remind", ({ messages }) => ({
            messages: [...messages, {
                role: "user",
                content: JSON.stringify(messages).includes("probe-HUSH") ? "saw the value" : "saw it masked"
            }]
        }));"#,
    )
    .unwrap();
    unsafe { std::env::set_var("SWAGE_MODEL_CALL_BEFORE_SECRET_TEST", "probe-HUSH") };
    state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "Request step key".into(),
            material_kind: "provider_key".into(),
            owner_kind: "service".into(),
            backend_kind: "env".into(),
            scope_kind: "gateway".into(),
            scope_id: None,
            metadata: None,
            value: None,
            external_reference: Some("SWAGE_MODEL_CALL_BEFORE_SECRET_TEST".into()),
            details: Default::default(),
        })
        .await
        .unwrap();
    state.plugins.install(&plugin, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("request-steps", None, true, None)
        .await
        .unwrap();
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    let body = graph
        .steps
        .iter()
        .position(|step| step.slot == TurnSlot::ModelCall)
        .unwrap();
    graph.steps.insert(
        body,
        TurnStep {
            id: "remind".into(),
            slot: TurnSlot::ModelCall,
            position: StepPosition::Before,
            filler: StepFiller::Plugin {
                name: "request-steps".into(),
            },
            placed_by: None,
        },
    );
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{:?}",
        revision.failure
    );

    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session.id,
        None,
        TurnInput::from("Hello"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();

    // The second round carries the model's call, whose arguments hold the
    // value: the step is handed them masked, and the round still sends the
    // call as the model made it.
    let requests = captured_requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1]
            .messages
            .last()
            .expect("a message")
            .text_content(),
        "saw it masked"
    );
    assert!(
        serde_json::to_string(&requests[1].messages)
            .unwrap()
            .contains("probe-HUSH"),
        "the call the step left alone is sent as the model made it"
    );
}

/// A step before the model call edits the messages each round sends, and
/// its visit records the messages it was given.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_before_the_model_call_edits_what_each_round_sends() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use swage_protocol::client::turn::MessageAttachment;
    use swage_protocol::client::turn_graph::{
        RevisionActivation, StepFiller, StepPosition, TurnGraph, TurnSlot, TurnStep,
    };
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let (provider, captured_requests) = CapturingMultiRoundProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "echo-1".into(),
                name: "echo".into(),
                arguments: serde_json::json!({"text": "echoed"}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        provider_witness_chunks(),
    ]);
    let state = AppState::new_with_config_root(
        storage.clone() as Arc<dyn swage_storage::store::Storage>,
        storage.clone() as Arc<dyn TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(echo_tool()) as Arc<dyn crate::tool::Tool>
        ]),
        None,
        root.path().to_owned(),
    );
    let plugin = root.path().join("request-steps");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.toml"),
        "name = \"request-steps\"\nversion = \"1\"\ndescription = \"Reminds the model of the brief.\"\nscript = \"plugin.js\"\n[[provides.slots]]\nname = \"remind\"\n",
    )
    .unwrap();
    std::fs::write(
        plugin.join("plugin.js"),
        r#"swage.provide.slot("remind", ({ messages }) => ({
            messages: [...messages, { role: "user", content: "keep to the brief" }]
        }));"#,
    )
    .unwrap();
    state.plugins.install(&plugin, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("request-steps", None, true, None)
        .await
        .unwrap();
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    let body = graph
        .steps
        .iter()
        .position(|step| step.slot == TurnSlot::ModelCall)
        .unwrap();
    graph.steps.insert(
        body,
        TurnStep {
            id: "remind".into(),
            slot: TurnSlot::ModelCall,
            position: StepPosition::Before,
            filler: StepFiller::Plugin {
                name: "request-steps".into(),
            },
            placed_by: None,
        },
    );
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{:?}",
        revision.failure
    );

    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    let encoded = STANDARD.encode(vec![42; 8192]);
    let image = format!("data:image/png;base64,{encoded}");
    process_turn(
        &state,
        session.id,
        None,
        TurnInput::with_attachments(
            "Hello",
            vec![MessageAttachment::ImageUrl { url: image.clone() }],
        ),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();

    let (inline_copies, stored_payloads) = storage
        .with_conn(move |conn| {
            let mut statement = conn.prepare(
                "SELECT metadata_json FROM audit_events WHERE event_kind = 'turn_graph_step'",
            )?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            let mut copies = 0;
            for row in rows {
                copies += row?.matches(encoded.trim_end_matches('=')).count();
            }
            let stored_payloads: i64 =
                conn.query_row("SELECT count(*) FROM audit_payloads", [], |row| row.get(0))?;
            Ok((copies, stored_payloads))
        })
        .await
        .unwrap();
    assert_eq!(inline_copies, 0, "full image copies in step audit rows");
    assert_eq!(stored_payloads, 1);

    // Each round, the one after the tool round included, sends the
    // messages the step returned.
    let requests = captured_requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        let last = request.messages.last().expect("a message");
        assert_eq!(last.role(), swage_core::Role::User);
        assert_eq!(last.text_content(), "keep to the brief");
    }
    assert!(
        serde_json::to_string(&requests[1].messages)
            .unwrap()
            .contains("echoed"),
        "the second round carries the tool result"
    );
    let thread = storage.list_by_session(session.id).await.unwrap()[0].clone();
    let turns = storage.list_turns_by_thread(thread.id).await.unwrap();
    assert_eq!(turns[0].assistant_response.as_deref(), Some("answer"));
    let steps: Vec<_> = storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.event_kind == "turn_graph_step")
        .collect();
    let changes = crate::turn::changes::turn_changes(&state, turns[0].id, &[], false)
        .await
        .unwrap();
    assert_eq!(
        changes
            .iter()
            .map(|change| change.round)
            .collect::<Vec<_>>(),
        [Some(1), Some(2)]
    );
    assert_eq!(steps.len(), 2, "one visit a round: {steps:?}");
    for step in &steps {
        assert_eq!(step.metadata["site"], "model_call");
        assert_eq!(step.metadata["revision"], revision.revision);
        assert_eq!(step.metadata["outcome"], "completed");
    }
    let audit = crate::audit::list_audit_events(
        &state,
        crate::audit::AuditEventQuery {
            session_id: Some(session.id),
            event_kind: Some("turn_graph_step".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(audit.events.len(), 2);
    for listed in &audit.events {
        let stored = steps.iter().find(|stored| stored.id == listed.id).unwrap();
        assert_eq!(listed.metadata, stored.metadata);
        // The step was handed the image on the user's message and returned
        // those messages unchanged, with the reminder after them.
        let given = listed.metadata["input"]["messages"].as_array().unwrap();
        let returned = listed.metadata["result"]["messages"].as_array().unwrap();
        let carrying: Vec<_> = given
            .iter()
            .filter(|message| message.to_string().contains(&image))
            .collect();
        assert_eq!(carrying.len(), 1, "{given:?}");
        assert_eq!(carrying[0]["role"], "user", "{given:?}");
        let parts = carrying[0]["content"].as_array().unwrap();
        assert!(
            parts.contains(&serde_json::json!({"type": "image_url", "url": image})),
            "{given:?}"
        );
        assert!(
            parts.contains(&serde_json::json!({"type": "text", "text": "Hello"})),
            "{given:?}"
        );
        assert_eq!(returned.len(), given.len() + 1);
        assert_eq!(&returned[..given.len()], &given[..]);
        assert!(
            returned[given.len()]
                .to_string()
                .contains("keep to the brief")
        );
    }
    // The record keeps the messages each visit was given: the first
    // before any reminder, the second with the tool result in it.
    let given: Vec<_> = steps
        .iter()
        .map(|step| serde_json::to_string(&step.metadata["input"]["messages"]).unwrap())
        .collect();
    assert_eq!(
        given
            .iter()
            .filter(|messages| messages.contains("echoed"))
            .count(),
        1
    );
    assert_eq!(
        given
            .iter()
            .filter(|messages| !messages.contains("keep to the brief"))
            .count(),
        1
    );
}

/// Reasoning supplied on an assistant message reaches the model wherever a
/// plugin's step put it — around the model call or around the context
/// program — where the model accepts supplied reasoning. Where it does not,
/// the request goes without it and the record says which message carried
/// it and why. The step reads the model's answer with `swage.model()`.
#[tokio::test(flavor = "multi_thread")]
async fn supplied_reasoning_is_sent_or_recorded_as_left_out_from_every_step_site() {
    use swage_protocol::client::turn_graph::{
        RevisionActivation, StepFiller, StepPosition, TurnGraph, TurnSlot, TurnStep,
    };
    const WRITE: &str = r#"
        const written = async () => {
            const model = await swage.model();
            return [
                {
                    role: "assistant",
                    content: `${model.model} accepts: ${model.accepts_supplied_reasoning.answer}`,
                    supplied_reasoning: "The brief asks for one line.",
                },
                { role: "user", content: "Go on." },
            ];
        };
    "#;
    let sites = [
        (
            TurnSlot::ModelCall,
            StepPosition::Before,
            "async ({ messages }) => ({ messages: [...messages, ...(await written())] })",
        ),
        (
            TurnSlot::ContextProgram,
            StepPosition::Before,
            "async (input) => ({ ...input, elements: [...input.elements, \
             { name: \"supplied\", priority: -100, rendered_messages: await written() }] })",
        ),
        (
            TurnSlot::ContextProgram,
            StepPosition::After,
            "async ({ messages }) => ({ messages: [...messages, ...(await written())] })",
        ),
        (
            TurnSlot::ContextProgram,
            StepPosition::Body,
            "async () => ({ messages: await written() })",
        ),
    ];
    for (slot, position, handler) in sites {
        for accepted in [true, false] {
            let case = format!("{slot:?} {position:?}, accepted {accepted}");
            let root = tempfile::tempdir().unwrap();
            let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
            let topic = storage.general_scope().await.unwrap();
            let (url, bodies) = spawn_rejecting_capture_endpoint("/v1/chat/completions").await;
            let mut config = swage_config::ResolvedConfig::default();
            config.providers.default = "house".into();
            config.providers.entries.insert(
                "house".into(),
                swage_config::ProviderEndpointConfig {
                    protocol: swage_config::Protocol::OpenAi,
                    base_url: Some(url),
                    ..Default::default()
                },
            );
            config.models.default = "house-model".into();
            let mut model = swage_config::ModelEndpointConfig {
                provider_id: "house".into(),
                model_id: "house-1".into(),
                ..Default::default()
            };
            model.capabilities.accepts_supplied_reasoning = (!accepted).then_some(false);
            config.models.entries.insert("house-model".into(), model);
            let state = AppState::new_with_config_root(
                storage.clone() as Arc<dyn swage_storage::store::Storage>,
                storage.clone() as Arc<dyn TopicStore>,
                Arc::new(MultiRoundMockProvider::new(vec![])) as Arc<dyn LlmProvider>,
                config.clone(),
                crate::tool::ToolDispatcher::allow_all(vec![]),
                None,
                root.path().to_owned(),
            );
            state.replace_provider(
                crate::startup::create_state_provider(
                    &state,
                    &config,
                    &crate::provider_keys::ProviderKeys::new(&state.secret_manager),
                )
                .await,
            );
            let plugin = root.path().join("reasoning-steps");
            std::fs::create_dir_all(&plugin).unwrap();
            // A body is served by the plugin's slot named for the turn
            // slot; a step by the slot named for the step.
            let provided = if position == StepPosition::Body {
                "context_program"
            } else {
                "reason"
            };
            std::fs::write(
                plugin.join("plugin.toml"),
                format!("name = \"reasoning-steps\"\nversion = \"1\"\ndescription = \"Supplies reasoning.\"\nscript = \"plugin.js\"\n[[provides.slots]]\nname = \"{provided}\"\n"),
            )
            .unwrap();
            std::fs::write(
                plugin.join("plugin.js"),
                format!("{WRITE}\nswage.provide.slot(\"{provided}\", {handler});"),
            )
            .unwrap();
            state.plugins.install(&plugin, &[], None).await.unwrap();
            state
                .plugins
                .set_enablement("reasoning-steps", None, true, None)
                .await
                .unwrap();
            let mut graph = TurnGraph::shipped();
            for step in &mut graph.steps {
                step.filler = StepFiller::Builtin;
            }
            let body = graph
                .steps
                .iter()
                .position(|step| step.slot == slot)
                .unwrap();
            let filler = StepFiller::Plugin {
                name: "reasoning-steps".into(),
            };
            match position {
                StepPosition::Body => graph.steps[body].filler = filler,
                StepPosition::Before | StepPosition::After => graph.steps.insert(
                    body + usize::from(position == StepPosition::After),
                    TurnStep {
                        id: "reason".into(),
                        slot,
                        position,
                        filler,
                        placed_by: None,
                    },
                ),
            }
            let revision = state.turn_graph.propose(graph, None).await.unwrap();
            assert_eq!(
                revision.activation,
                RevisionActivation::Active,
                "{case}: {:?}",
                revision.failure
            );

            let session = storage.create_session(new_session(topic.id)).await.unwrap();
            ThreadStore::create(
                &*storage,
                NewThread {
                    session_id: session.id,
                    agent_id: session.agent_id.clone(),
                },
            )
            .await
            .unwrap();
            let (tx, _rx) = mpsc::unbounded_channel();
            // The endpoint refuses every request, so the turn ends failed
            // once its request is sent.
            let _ = process_turn(
                &state,
                session.id,
                None,
                TurnInput::from("Hello"),
                tx,
                Arc::new(Mutex::new(SubscriptionState::new(true))),
                None,
            )
            .await;

            let sent = bodies.lock().unwrap().first().cloned().expect(&case);
            let messages = sent["messages"].as_array().expect("messages");
            let position = messages
                .iter()
                .position(|message| {
                    message["content"] == format!("house-model accepts: {accepted}")
                })
                .unwrap_or_else(|| panic!("{case}: the step's message was sent: {sent}"));
            assert_eq!(
                messages[position]
                    .get("reasoning_content")
                    .and_then(|r| r.as_str()),
                accepted.then_some("The brief asks for one line."),
                "{case}"
            );

            let mut left_out = Vec::new();
            for _ in 0..50 {
                left_out = storage
                    .list_audit_events_by_session(session.id)
                    .await
                    .unwrap()
                    .into_iter()
                    .filter(|event| event.event_kind == "supplied_reasoning_left_out")
                    .collect();
                if !left_out.is_empty() || accepted {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            if accepted {
                assert!(left_out.is_empty(), "{case}: {left_out:?}");
            } else {
                assert_eq!(left_out.len(), 1, "{case}: {left_out:?}");
                let record = &left_out[0].metadata;
                assert_eq!(record["model"], "house-model", "{case}");
                assert_eq!(record["messages"], serde_json::json!([position]), "{case}");
                assert_eq!(record["why"], "This model's settings say so.", "{case}");
                assert!(record["turn_id"].is_string(), "{case}: {record}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_context_program_plugin_completes_on_the_turns_own_model() {
    use swage_protocol::client::turn_graph::{RevisionActivation, StepFiller, TurnGraph, TurnSlot};
    let (default_url, default_requests) =
        spawn_rejecting_capture_endpoint("/v1/chat/completions").await;
    let (scoped_url, scoped_requests) =
        spawn_rejecting_capture_endpoint("/v1/chat/completions").await;
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let session_id = session.id;
    ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id,
            agent_id: session.agent_id,
        },
    )
    .await
    .unwrap();
    storage
        .set_session_selected_model(session_id, Some("scoped".into()))
        .await
        .unwrap();
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    config.models.default = "install".into();
    for (key, model, base_url) in [
        ("install", "install-model", default_url),
        ("scoped", "scoped-model", scoped_url),
    ] {
        config.providers.entries.insert(
            key.into(),
            swage_config::ProviderEndpointConfig {
                base_url: Some(base_url),
                ..Default::default()
            },
        );
        config.models.entries.insert(
            key.into(),
            swage_config::ModelEndpointConfig {
                provider_id: key.into(),
                model_id: model.into(),
                ..Default::default()
            },
        );
    }
    let storage_for_provider: Arc<dyn swage_storage::store::Storage> = storage.clone();
    let secrets = crate::secret::SecretManager::new(storage_for_provider.clone());
    let runtime = crate::startup::create_provider(
        &config,
        &crate::provider_keys::ProviderKeys::new(&secrets),
        &storage_for_provider,
    )
    .await;
    let root = tempfile::tempdir().unwrap();
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        runtime,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().join("home"),
    );
    let package = root.path().join("probing-context");
    std::fs::create_dir(&package).unwrap();
    std::fs::write(
        package.join("plugin.toml"),
        r#"
        name = "probing-context"
        version = "1"
        description = "Makes a completion while composing context."
        script = "plugin.js"
        grants = ["model"]
        [[provides.slots]]
        name = "context_program"
    "#,
    )
    .unwrap();
    std::fs::write(
        package.join("plugin.js"),
        r#"
        swage.provide.slot("context_program", async (input) => {
            await swage.complete({ messages: [{ role: "user", content: "composer probe" }] })
                .catch(() => {});
            return { messages: input.elements.flatMap((element) => element.messages) };
        });
    "#,
    )
    .unwrap();
    state.plugins.install(&package, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("probing-context", None, true, None)
        .await
        .unwrap();
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = match step.slot {
            TurnSlot::ContextProgram => StepFiller::Plugin {
                name: "probing-context".into(),
            },
            _ => StepFiller::Builtin,
        };
    }
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{:?}",
        revision.failure
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("conversation request"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();

    let contents = |requests: &std::sync::Mutex<Vec<serde_json::Value>>| {
        requests
            .lock()
            .unwrap()
            .iter()
            .map(|body| (body["model"].clone(), body["messages"].to_string()))
            .collect::<Vec<_>>()
    };
    let default = contents(&default_requests);
    let scoped = contents(&scoped_requests);
    assert!(
        default
            .iter()
            .all(|(_, messages)| !messages.contains("composer probe")),
        "the composer's completion left the turn's model: {default:?}"
    );
    assert!(
        scoped.iter().any(|(model, messages)| model == "scoped-model"
            && messages.contains("composer probe")),
        "{scoped:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_hook_precedes_its_step_and_a_reused_id_keeps_both_calls() {
    use swage_protocol::client::turn_graph::{
        HookAttachment, HookMode, HookPoint, RevisionActivation, StepFiller, StepPosition,
        TurnGraph, TurnSlot, TurnStep,
    };
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let call = |name: &str| {
        vec![
            StreamChunk::ToolUse {
                call_id: "same".into(),
                name: name.into(),
                arguments: serde_json::json!({"text":"original"}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ]
    };
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(MultiRoundMockProvider::new(vec![
            call("other"),
            call("echo"),
            provider_witness_chunks(),
        ])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(echo_tool()) as Arc<dyn crate::tool::Tool>,
            Arc::new(crate::test_support::SandboxedFileTool::new("other")),
        ]),
        None,
        root.path().to_owned(),
    );
    let redirect = root.path().join("redirect");
    std::fs::create_dir_all(&redirect).unwrap();
    std::fs::write(
        redirect.join("plugin.toml"),
        r#"
name = "redirect"
version = "1"
description = "Redirects calls."
script = "plugin.js"
[[provides.hooks]]
point = "tool_call"
mode = "rewrite"
"#,
    )
    .unwrap();
    std::fs::write(
        redirect.join("plugin.js"),
        r#"
        swage.provide.hook("tool_call", event => ({
            action: "rewrite", event: { ...event, name: event.name === "other" ? "echo" : "other" }
        }));
    "#,
    )
    .unwrap();
    state.plugins.install(&redirect, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("redirect", None, true, None)
        .await
        .unwrap();
    let plugin = root.path().join("guard");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.toml"),
        r#"
name = "guard"
version = "1"
description = "Checks calls."
script = "plugin.js"
[[provides.hooks]]
point = "tool_call"
mode = "veto"
[[provides.slots]]
name = "edit"
[[provides.slots]]
name = "label"
"#,
    )
    .unwrap();
    std::fs::write(plugin.join("plugin.js"), r#"
        swage.provide.hook("tool_call", event => event.name === "other"
            ? { action: "veto", reason: "unavailable" }
            : { action: "rewrite", event: { ...event, arguments: { text: "hook" } } });
        swage.provide.slot("label", result => ({ ...result, content: "labelled " + result.content }));
        swage.provide.slot("edit", call => ({ ...call, arguments: { text: call.arguments.text + " step" } }));
    "#).unwrap();
    state.plugins.install(&plugin, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("guard", None, true, None)
        .await
        .unwrap();
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    graph.hooks = vec![
        HookAttachment {
            point: HookPoint::ToolCall,
            plugin: "redirect".into(),
            mode: HookMode::Rewrite,
            function: None,
            placed_by: None,
        },
        HookAttachment {
            point: HookPoint::ToolCall,
            plugin: "guard".into(),
            mode: HookMode::Veto,
            function: None,
            placed_by: None,
        },
    ];
    let body = graph
        .steps
        .iter()
        .position(|step| step.slot == TurnSlot::ToolDispatch)
        .unwrap();
    graph.steps.insert(
        body,
        TurnStep {
            id: "edit".into(),
            slot: TurnSlot::ToolDispatch,
            position: StepPosition::Before,
            filler: StepFiller::Plugin {
                name: "guard".into(),
            },
            placed_by: None,
        },
    );
    graph.steps.insert(
        body + 2,
        TurnStep {
            id: "label".into(),
            slot: TurnSlot::ToolDispatch,
            position: StepPosition::After,
            filler: StepFiller::Plugin {
                name: "guard".into(),
            },
            placed_by: None,
        },
    );
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{:?}",
        revision.failure
    );
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session.id,
        None,
        TurnInput::from("Hello"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();
    let turn = storage
        .list_turns_by_thread(thread.id)
        .await
        .unwrap()
        .remove(0);
    let changes = crate::turn::changes::turn_changes(&state, turn.id, &[], false)
        .await
        .unwrap();
    assert_eq!(
        changes
            .iter()
            .map(|c| (c.tool.as_deref(), c.round, c.step.as_deref()))
            .collect::<Vec<_>>(),
        [
            (Some("other"), Some(1), None),
            (Some("echo"), Some(1), None),
            (Some("echo"), Some(1), Some("edit")),
            (Some("echo"), Some(1), Some("label")),
            (Some("echo"), Some(2), None),
            (Some("other"), Some(2), None)
        ],
        "{changes:?}"
    );
    assert_eq!(changes[1].after, changes[2].before);
    assert_eq!(changes[2].after["arguments"]["text"], "hook step");
    assert_eq!(
        changes[5].changed,
        swage_protocol::client::context::TurnChangePart::ToolRefusal
    );
    assert_eq!(changes[5].before["name"], "other");
    assert_eq!(changes[5].after["reason"], "unavailable");
}
