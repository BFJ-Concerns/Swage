use super::*;
use crate::test_support::MockProvider;
use async_trait::async_trait;
use std::{path::Path, pin::Pin, time::Duration};
use swage_core::{
    CompletionResponse, ProviderError, StreamChunk, ToolCompletionRequest, ToolCompletionResponse,
};
use swage_protocol::client::turn_graph::{RevisionActivation, StepFiller, TurnGraph};
use swage_storage::store::{AuditStore, SessionStore, TopicStore};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

async fn install(
    state: &AppState,
    directory: &Path,
    revision: u32,
    attachment: &HookAttachment,
    script: &str,
) {
    std::fs::create_dir_all(directory).unwrap();
    let membership = attachment
        .variant_location()
        .map_or_else(String::new, |location| {
            format!("variant_of = [{location:?}]")
        });
    let point = attachment.point.as_str();
    let mode = match attachment.mode {
        HookMode::Observe => "observe",
        HookMode::Veto => "veto",
        HookMode::Rewrite => "rewrite",
    };
    std::fs::write(directory.join("plugin.toml"), format!(
        "name = \"{}\"\nversion = \"{revision}\"\ndescription = \"Hook fixture.\"\nscript = \"plugin.js\"\ngrants = [\"model\"]\n{membership}\n[[provides.hooks]]\npoint = \"{point}\"\nmode = \"{mode}\"",
        attachment.plugin,
    )).unwrap();
    std::fs::write(directory.join("plugin.js"), script).unwrap();
    state.plugins.install(directory, &[], None).await.unwrap();
}

async fn graph(state: &AppState, hook: HookAttachment) -> Arc<crate::turn_graph::ActiveGraph> {
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    graph.hooks = vec![hook];
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(revision.activation, RevisionActivation::Active);
    state.turn_graph.active()
}

#[tokio::test(flavor = "multi_thread")]
async fn captured_direct_and_shared_hooks_keep_their_veto_until_disabled() {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let provider: Arc<dyn LlmProvider> = Arc::new(MockProvider::new(Vec::new()));
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        provider.clone(),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    let config = state.active_config();
    let context = slot_context(Some(session.id), &session.agent_id, root.path());
    let turn = HookTurn {
        topic_id: Some(topic.id),
        config: &config,
        turn_id: Some(Uuid::new_v4()),
        provider: &provider,
        stop: None,
    };
    for (name, function) in [("direct-hook", None), ("shared-hook", Some("guard".into()))] {
        let attachment = HookAttachment {
            plugin: name.into(),
            point: HookPoint::ToolCall,
            mode: HookMode::Veto,
            function,
            placed_by: None,
        };
        let directory = root.path().join(name);
        install(&state, &directory, 1, &attachment,
            r#"swage.provide.hook("tool_call", () => ({ action: "veto", reason: "captured veto" }));"#).await;
        state
            .plugins
            .set_enablement(name, None, true, None)
            .await
            .unwrap();
        let graph = graph(&state, attachment).await;
        let hooks = hooks_for_turn(&state, &graph, HookPoint::ToolCall, &context, &turn).await;

        install(
            &state,
            &directory,
            2,
            &graph.graph.hooks[0],
            r#"swage.provide.hook("tool_call", () => ({ action: "continue" }));"#,
        )
        .await;
        let hook = PluginCallHook::new(
            hooks.attached,
            None,
            swage_core::RegisteredSecretValues::default(),
        );
        let tool_context = swage_tool::context::MockToolContext::new("gateway", "session");
        let result = hook
            .before_dispatch("sample", json!({}), &tool_context)
            .await;
        assert!(
            matches!(&result, CallHookDecision::Veto(Some(reason)) if reason == "captured veto")
        );

        state
            .plugins
            .set_enablement(name, Some(topic.id), false, None)
            .await
            .unwrap();
        let result = hook
            .before_dispatch("sample", json!({}), &tool_context)
            .await;
        assert!(matches!(result, CallHookDecision::Continue(_)));
    }
}

struct WaitingProvider {
    started: Notify,
    attributed: std::sync::Mutex<Option<CompletionAttribution>>,
}

#[async_trait]
impl LlmProvider for WaitingProvider {
    fn model_id(&self) -> &str {
        "scoped-model"
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        assert!(
            request.model.is_none(),
            "the hook left the model to its provider"
        );
        *self.attributed.lock().unwrap() = current_attribution();
        self.started.notify_one();
        std::future::pending().await
    }

    async fn complete_with_tools(
        &self,
        _: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("a hook completion has no tools")
    }

    fn stream(
        &self,
        _: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        unreachable!("a hook completion is unary")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_hook_settles_its_scoped_completion_against_the_turn() {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let scoped = Arc::new(WaitingProvider {
        started: Notify::new(),
        attributed: std::sync::Mutex::new(None),
    });
    let provider: Arc<dyn LlmProvider> = scoped.clone();
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(MockProvider::new(Vec::new())),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    let attachment = HookAttachment {
        plugin: "boundary-hook".into(),
        point: HookPoint::TurnStart,
        mode: HookMode::Observe,
        function: None,
        placed_by: None,
    };
    install(
        &state,
        &root.path().join("hook"),
        1,
        &attachment,
        r#"
        swage.provide.hook("turn_start", async () => {
            await swage.complete({ messages: [{ role: "user", content: "observe" }] });
            return { action: "continue" };
        });
    "#,
    )
    .await;
    state
        .plugins
        .set_enablement(&attachment.plugin, None, true, None)
        .await
        .unwrap();
    let graph = graph(&state, attachment).await;
    let config = state.active_config();
    let context = slot_context(Some(session.id), &session.agent_id, root.path());
    let stop = CancellationToken::new();
    let turn_id = Uuid::new_v4();
    let hooks = hooks_for_turn(
        &state,
        &graph,
        HookPoint::TurnStart,
        &context,
        &HookTurn {
            topic_id: Some(topic.id),
            config: &config,
            turn_id: Some(turn_id),
            provider: &provider,
            stop: Some(&TurnStop::current(&stop)),
        },
    )
    .await;
    let cancel = async {
        scoped.started.notified().await;
        let attribution = scoped.attributed.lock().unwrap().take().unwrap();
        assert_eq!(attribution.session_id, session.id);
        assert_eq!(attribution.turn_id, Some(turn_id));
        stop.cancel();
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(observe(&hooks.attached, "turn_start", json!({})), cancel);
    })
    .await
    .unwrap();
    let events = storage
        .list_audit_events_by_session(session.id)
        .await
        .unwrap();
    for (kind, outcome) in [
        ("plugin_completion_started", "started"),
        ("plugin_completion", "interrupted"),
    ] {
        let event = events
            .iter()
            .find(|event| event.event_kind == kind)
            .expect(kind);
        assert_eq!(event.metadata["turn_id"], json!(turn_id));
        assert_eq!(event.metadata["outcome"], outcome);
    }
}

/// A hook whose answer the gateway cannot use leaves the event as it was and
/// tells the plugin's author, in the audit trail, what was wrong with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_hook_answer_of_the_wrong_shape_is_recorded_with_what_was_wrong() {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let provider: Arc<dyn LlmProvider> = Arc::new(MockProvider::new(Vec::new()));
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        provider.clone(),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    let config = state.active_config();
    let context = slot_context(Some(session.id), &session.agent_id, root.path());
    let turn = HookTurn {
        topic_id: Some(topic.id),
        config: &config,
        turn_id: Some(Uuid::new_v4()),
        provider: &provider,
        stop: None,
    };
    let tool_context = swage_tool::context::MockToolContext::new("gateway", "session");
    let cases = [
        (
            r#"swage.provide.hook("tool_call", (event) => ({ action: "rewrite", arguments: { path: "/tmp" } }));"#,
            "a rewrite has no `event`",
        ),
        (
            r#"swage.provide.hook("tool_call", (event) => ({ action: "rewrite", event: { name: event.name, args: {} } }));"#,
            "`arguments` is not an object",
        ),
        (
            r#"swage.provide.hook("tool_call", () => ({ action: "replace" }));"#,
            "\"replace\"",
        ),
    ];
    for (revision, (script, problem)) in (1..).zip(cases) {
        let attachment = HookAttachment {
            plugin: "misshapen".into(),
            point: HookPoint::ToolCall,
            mode: HookMode::Rewrite,
            function: None,
            placed_by: None,
        };
        install(
            &state,
            &root.path().join(format!("misshapen-{revision}")),
            revision,
            &attachment,
            script,
        )
        .await;
        state
            .plugins
            .set_enablement("misshapen", None, true, None)
            .await
            .unwrap();
        let graph = graph(&state, attachment).await;
        let hooks = hooks_for_turn(&state, &graph, HookPoint::ToolCall, &context, &turn).await;
        let hook = PluginCallHook::new(
            hooks.attached,
            None,
            swage_core::RegisteredSecretValues::default(),
        );
        let decision = hook
            .before_dispatch("sample", json!({ "path": "/etc" }), &tool_context)
            .await;
        assert!(
            matches!(&decision, CallHookDecision::Continue(params) if *params == json!({ "path": "/etc" })),
            "{problem}: the call goes on as raised"
        );
        let recorded = storage
            .list_audit_events_by_session(session.id)
            .await
            .unwrap()
            .into_iter()
            .find(|event| {
                event.event_kind == "plugin_hook_answer_unused"
                    && event.metadata["revision"] == json!(revision)
            })
            .unwrap_or_else(|| panic!("{problem}: the unused answer is recorded"));
        assert_eq!(recorded.entity_id, "misshapen");
        assert!(
            recorded.metadata["problem"]
                .as_str()
                .is_some_and(|said| said.contains(problem)),
            "{problem}: {:?}",
            recorded.metadata
        );
    }
}

/// A gateway with one session, the turn-graph revision that attaches
/// `attachment`, and the hooks it resolves for a turn that `stop` ends.
async fn attached_hook(
    root: &Path,
    attachment: HookAttachment,
    script: &str,
    stop: &CancellationToken,
) -> (AppState, Uuid, Uuid, TurnHooks) {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let provider: Arc<dyn LlmProvider> = Arc::new(MockProvider::new(Vec::new()));
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        provider.clone(),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.to_owned(),
    );
    install(&state, &root.join("hook"), 1, &attachment, script).await;
    state
        .plugins
        .set_enablement(&attachment.plugin, None, true, None)
        .await
        .unwrap();
    let point = attachment.point;
    let graph = graph(&state, attachment).await;
    let config = state.active_config();
    let context = slot_context(Some(session.id), &session.agent_id, root);
    let turn_id = Uuid::new_v4();
    let hooks = hooks_for_turn(
        &state,
        &graph,
        point,
        &context,
        &HookTurn {
            topic_id: Some(topic.id),
            config: &config,
            turn_id: Some(turn_id),
            provider: &provider,
            stop: Some(&TurnStop::current(stop)),
        },
    )
    .await;
    (state, session.id, turn_id, hooks)
}

/// A hook that throws leaves the event as it was, and the audit trail says
/// which plugin's hook failed, at which point and turn, and why.
#[tokio::test(flavor = "multi_thread")]
async fn a_hook_that_fails_is_recorded_with_why() {
    let root = tempfile::tempdir().unwrap();
    let stop = CancellationToken::new();
    let (state, session_id, turn_id, hooks) = attached_hook(
        root.path(),
        HookAttachment {
            plugin: "thrower".into(),
            point: HookPoint::TurnStart,
            mode: HookMode::Observe,
            function: None,
            placed_by: None,
        },
        r#"swage.provide.hook("turn_start", () => { throw new Error("the ledger is closed"); });"#,
        &stop,
    )
    .await;
    let (_, slot) = &hooks.attached[0];
    let action = slot.hook("turn_start", HookMode::Observe, json!({})).await;
    assert_eq!(action, HookAction::Continue);
    let events = state
        .storage
        .list_audit_events_by_session(session_id)
        .await
        .unwrap();
    let failed = events
        .iter()
        .find(|event| event.event_kind == "plugin_hook_failed")
        .expect("the failure is recorded");
    assert_eq!(failed.entity_id, "thrower");
    assert_eq!(failed.metadata["point"], "turn_start");
    assert_eq!(failed.metadata["turn_id"], json!(turn_id));
    assert_eq!(failed.metadata["revision"], 1);
    assert!(
        failed.metadata["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("the ledger is closed")),
        "{:?}",
        failed.metadata
    );
}

/// A hook at a variant location is recorded as admitted only when its
/// handler is run: on a turn already stopped it is recorded as skipped,
/// with why, and its handler is not run.
#[tokio::test(flavor = "multi_thread")]
async fn a_hook_on_a_stopped_turn_is_skipped_not_admitted() {
    let root = tempfile::tempdir().unwrap();
    let stop = CancellationToken::new();
    let (state, session_id, turn_id, hooks) = attached_hook(
        root.path(),
        HookAttachment {
            plugin: "vetoer".into(),
            point: HookPoint::MessageInbound,
            mode: HookMode::Veto,
            function: Some("guard".into()),
            placed_by: None,
        },
        r#"swage.provide.hook("message_inbound", () => ({ action: "veto", reason: "ran" }));"#,
        &stop,
    )
    .await;
    let (_, slot) = &hooks.attached[0];
    let kinds = |events: &[swage_storage::model::AuditEvent], kind: &str| {
        events
            .iter()
            .filter(|event| {
                event.event_kind == kind && event.entity_id == "hooks.message_inbound.guard"
            })
            .cloned()
            .collect::<Vec<_>>()
    };

    stop.cancel();
    let action = slot
        .hook(
            "message_inbound",
            HookMode::Veto,
            json!({ "content": "hello" }),
        )
        .await;
    assert_eq!(action, HookAction::Continue, "the handler did not run");
    let events = state
        .storage
        .list_audit_events_by_session(session_id)
        .await
        .unwrap();
    assert!(kinds(&events, "plugin_hook_admitted").is_empty());
    let skipped = kinds(&events, "plugin_hook_skipped");
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0].metadata["reason"], "the turn was stopped");
    assert_eq!(skipped[0].metadata["turn_id"], json!(turn_id));
}

/// A hook whose handler runs is recorded as admitted with the package that
/// served it.
#[tokio::test(flavor = "multi_thread")]
async fn a_hook_whose_handler_runs_is_admitted() {
    let root = tempfile::tempdir().unwrap();
    let stop = CancellationToken::new();
    let (state, session_id, _, hooks) = attached_hook(
        root.path(),
        HookAttachment {
            plugin: "vetoer".into(),
            point: HookPoint::MessageInbound,
            mode: HookMode::Veto,
            function: Some("guard".into()),
            placed_by: None,
        },
        r#"swage.provide.hook("message_inbound", () => ({ action: "veto", reason: "ran" }));"#,
        &stop,
    )
    .await;
    let (_, slot) = &hooks.attached[0];
    let action = slot
        .hook(
            "message_inbound",
            HookMode::Veto,
            json!({ "content": "hello" }),
        )
        .await;
    assert_eq!(action, HookAction::Veto(Some("ran".into())));
    let events = state
        .storage
        .list_audit_events_by_session(session_id)
        .await
        .unwrap();
    let admitted: Vec<_> = events
        .iter()
        .filter(|event| event.event_kind == "plugin_hook_admitted")
        .collect();
    assert_eq!(admitted.len(), 1);
    assert_eq!(admitted[0].metadata["plugin"], "vetoer");
    assert_eq!(admitted[0].metadata["revision"], 1);
}

/// A hook stopped while it waits for its plugin's isolate, busy with another
/// session's hook, never ran: it is recorded as skipped, not admitted, and no
/// failure of a handler is recorded for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_hook_stopped_while_waiting_for_the_isolate_is_not_admitted() {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let busy = Arc::new(WaitingProvider {
        started: Notify::new(),
        attributed: std::sync::Mutex::new(None),
    });
    let provider: Arc<dyn LlmProvider> = busy.clone();
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(MockProvider::new(Vec::new())),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    let attachment = HookAttachment {
        plugin: "waiter".into(),
        point: HookPoint::TurnStart,
        mode: HookMode::Observe,
        function: Some("watch".into()),
        placed_by: None,
    };
    install(
        &state,
        &root.path().join("hook"),
        1,
        &attachment,
        r#"swage.provide.hook("turn_start", async () => {
            await swage.complete({ messages: [{ role: "user", content: "hold" }] });
            return { action: "continue" };
        });"#,
    )
    .await;
    state
        .plugins
        .set_enablement("waiter", None, true, None)
        .await
        .unwrap();
    let graph = graph(&state, attachment).await;
    let config = state.active_config();
    let mut turns = Vec::new();
    for _ in 0..2 {
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let stop = CancellationToken::new();
        let context = slot_context(Some(session.id), &session.agent_id, root.path());
        let hooks = hooks_for_turn(
            &state,
            &graph,
            HookPoint::TurnStart,
            &context,
            &HookTurn {
                topic_id: Some(topic.id),
                config: &config,
                turn_id: Some(Uuid::new_v4()),
                provider: &provider,
                stop: Some(&TurnStop::current(&stop)),
            },
        )
        .await;
        turns.push((
            session.id,
            stop,
            hooks.attached.into_iter().next().unwrap().1,
        ));
    }
    let (holding_session, holding_stop, holding) = &turns[0];
    let (waiting_session, waiting_stop, waiting) = &turns[1];
    let holder = holding.hook("turn_start", HookMode::Observe, json!({}));
    let waiter = waiting.hook("turn_start", HookMode::Observe, json!({}));
    let stops = async {
        busy.started.notified().await;
        // The second invocation is queued behind the first by now or soon
        // after; either way it has not reached the isolate.
        tokio::time::sleep(Duration::from_millis(100)).await;
        waiting_stop.cancel();
        tokio::time::sleep(Duration::from_millis(100)).await;
        holding_stop.cancel();
    };
    tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(holder, waiter, stops);
    })
    .await
    .unwrap();

    let at = |session_id: Uuid| {
        let storage = storage.clone();
        async move {
            storage
                .list_audit_events_by_session(session_id)
                .await
                .unwrap()
        }
    };
    let waited = at(*waiting_session).await;
    assert!(
        !waited
            .iter()
            .any(|event| event.event_kind == "plugin_hook_admitted"),
        "{waited:#?}"
    );
    assert!(
        !waited
            .iter()
            .any(|event| event.event_kind == "plugin_hook_failed"),
        "{waited:#?}"
    );
    let skipped: Vec<_> = waited
        .iter()
        .filter(|event| event.event_kind == "plugin_hook_skipped")
        .collect();
    assert_eq!(skipped.len(), 1, "{waited:#?}");
    assert_eq!(skipped[0].metadata["reason"], "the turn was stopped");

    let held = at(*holding_session).await;
    assert!(
        held.iter()
            .any(|event| event.event_kind == "plugin_hook_admitted"),
        "the handler that ran is admitted: {held:#?}"
    );
    assert!(
        held.iter()
            .any(|event| event.event_kind == "plugin_hook_failed"
                && event.metadata["reason"].as_str().is_some_and(
                    |reason| reason.starts_with("the turn was stopped while the handler ran")
                )),
        "{held:#?}"
    );
}

/// A hook attached directly, with no variant location, on a turn already
/// stopped is not run, and the audit trail says it was stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_direct_hook_on_a_stopped_turn_is_recorded_as_stopped() {
    let root = tempfile::tempdir().unwrap();
    let stop = CancellationToken::new();
    let (state, session_id, turn_id, hooks) = attached_hook(
        root.path(),
        HookAttachment {
            plugin: "vetoer".into(),
            point: HookPoint::MessageInbound,
            mode: HookMode::Veto,
            function: None,
            placed_by: None,
        },
        r#"swage.provide.hook("message_inbound", () => ({ action: "veto", reason: "ran" }));"#,
        &stop,
    )
    .await;
    let (_, slot) = &hooks.attached[0];
    stop.cancel();
    let action = slot
        .hook(
            "message_inbound",
            HookMode::Veto,
            json!({ "content": "hello" }),
        )
        .await;
    assert_eq!(action, HookAction::Continue, "the handler did not run");
    let events = state
        .storage
        .list_audit_events_by_session(session_id)
        .await
        .unwrap();
    let failed: Vec<_> = events
        .iter()
        .filter(|event| event.event_kind == "plugin_hook_failed")
        .collect();
    assert_eq!(failed.len(), 1, "{events:#?}");
    assert_eq!(
        failed[0].metadata["reason"],
        "the turn was stopped before the handler started"
    );
    assert_eq!(failed[0].metadata["turn_id"], json!(turn_id));
}

/// A provider that fails at once, saying that it was asked.
struct RefusingProvider {
    asked: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl LlmProvider for RefusingProvider {
    fn model_id(&self) -> &str {
        "refusing-model"
    }

    async fn complete(&self, _: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.asked.store(true, std::sync::atomic::Ordering::SeqCst);
        Err(ProviderError::Network {
            provider: "refusing".into(),
            message: "no answer".into(),
        })
    }

    async fn complete_with_tools(
        &self,
        _: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("a hook completion has no tools")
    }

    fn stream(
        &self,
        _: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        unreachable!("a hook completion is unary")
    }
}

/// A veto a hook had returned when its turn's Stop arrived is not applied,
/// and the audit trail says why.
#[tokio::test(flavor = "multi_thread")]
async fn a_veto_given_as_the_turn_was_stopped_is_not_applied() {
    let root = tempfile::tempdir().unwrap();
    let refusing = Arc::new(RefusingProvider {
        asked: std::sync::atomic::AtomicBool::new(false),
    });
    let stop = CancellationToken::new();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(MockProvider::new(Vec::new())),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    let attachment = HookAttachment {
        plugin: "late-vetoer".into(),
        point: HookPoint::MessageInbound,
        mode: HookMode::Veto,
        function: None,
        placed_by: None,
    };
    install(
        &state,
        &root.path().join("hook"),
        1,
        &attachment,
        r#"swage.provide.hook("message_inbound", async () => {
            try {
                await swage.complete({ messages: [{ role: "user", content: "ask" }] });
            } catch (_) {}
            return { action: "veto", reason: "late" };
        });"#,
    )
    .await;
    state
        .plugins
        .set_enablement("late-vetoer", None, true, None)
        .await
        .unwrap();
    let graph = graph(&state, attachment).await;
    let config = state.active_config();
    let context = slot_context(Some(session.id), &session.agent_id, root.path());
    let provider: Arc<dyn LlmProvider> = refusing.clone();
    let hooks = hooks_for_turn(
        &state,
        &graph,
        HookPoint::MessageInbound,
        &context,
        &HookTurn {
            topic_id: Some(topic.id),
            config: &config,
            turn_id: Some(Uuid::new_v4()),
            provider: &provider,
            stop: Some(&TurnStop::current(&stop)),
        },
    )
    .await;
    let (_, slot) = &hooks.attached[0];
    let hook = slot.hook(
        "message_inbound",
        HookMode::Veto,
        json!({ "content": "hello" }),
    );
    tokio::pin!(hook);
    // Drive the hook until its handler is past its host call, then leave
    // it unpolled while the handler answers, and stop the turn before the
    // hook reads the answer.
    tokio::time::timeout(Duration::from_secs(20), async {
        while !refusing.asked.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(
                futures::poll!(hook.as_mut()).is_pending(),
                "the hook waits on its handler"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    stop.cancel();
    let action = tokio::time::timeout(Duration::from_secs(20), hook)
        .await
        .unwrap();
    assert_eq!(action, HookAction::Continue);
    let events = storage
        .list_audit_events_by_session(session.id)
        .await
        .unwrap();
    assert!(
        events.iter().any(|event| event.event_kind == "plugin_hook_failed"
            && event.metadata["reason"]
                == "the turn was stopped as the handler answered, so its answer was not applied"),
        "{events:#?}"
    );
}

/// A hook at a variant location whose session's variant cannot be chosen is
/// recorded as skipped for that reason, not as served by no package.
#[tokio::test(flavor = "multi_thread")]
async fn a_hook_whose_variant_cannot_be_chosen_is_recorded_as_that() {
    let root = tempfile::tempdir().unwrap();
    let stop = CancellationToken::new();
    let attachment = HookAttachment {
        plugin: "vetoer".into(),
        point: HookPoint::MessageInbound,
        mode: HookMode::Veto,
        function: Some("guard".into()),
        placed_by: None,
    };
    let (state, first_session_id, _, _) = attached_hook(
        root.path(),
        attachment,
        r#"swage.provide.hook("message_inbound", () => ({ action: "continue" }));"#,
        &stop,
    )
    .await;
    // A session that has drawn no variant here yet, so the selection is made
    // under the configuration below.
    let topic_id = state
        .storage
        .get_session(first_session_id)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    let session = state
        .storage
        .create_session(swage_storage::fixtures::new_session(topic_id))
        .await
        .unwrap();
    let session_id = session.id;
    let mut config = state.active_config().clone();
    config.experimentation.locations.insert(
        "hooks.message_inbound.guard".into(),
        swage_config::model::ExperimentLocationConfig {
            enabled: true,
            forced_variant: Some("absent".into()),
        },
    );
    let provider: Arc<dyn LlmProvider> = Arc::new(MockProvider::new(Vec::new()));
    let turn_id = Uuid::new_v4();
    let hooks = hooks_for_turn(
        &state,
        &state.turn_graph.active(),
        HookPoint::MessageInbound,
        &slot_context(Some(session_id), &session.agent_id, root.path()),
        &HookTurn {
            topic_id: Some(session.topic_id),
            config: &config,
            turn_id: Some(turn_id),
            provider: &provider,
            stop: Some(&TurnStop::current(&stop)),
        },
    )
    .await;
    assert!(hooks.attached.is_empty());
    assert_eq!(hooks.skipped.len(), 1);
    let events = state
        .storage
        .list_audit_events_by_session(session_id)
        .await
        .unwrap();
    let skipped: Vec<_> = events
        .iter()
        .filter(|event| {
            event.event_kind == "plugin_hook_skipped" && event.metadata["turn_id"] == json!(turn_id)
        })
        .collect();
    assert_eq!(skipped.len(), 1, "{events:#?}");
    assert!(
        skipped[0].metadata["reason"]
            .as_str()
            .is_some_and(|reason| reason.starts_with("the session's variant could not be chosen")),
        "{:?}",
        skipped[0].metadata
    );
}

/// A hook on a tool call dropped with the call's dispatch, as the agent
/// drops it at a Stop, has an outcome in the audit trail by the time the
/// gateway's shutdown has drained plugin invocations.
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_call_hook_dropped_with_its_call_is_recorded() {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let busy = Arc::new(WaitingProvider {
        started: Notify::new(),
        attributed: std::sync::Mutex::new(None),
    });
    let provider: Arc<dyn LlmProvider> = busy.clone();
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(MockProvider::new(Vec::new())),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    let attachment = HookAttachment {
        plugin: "call-guard".into(),
        point: HookPoint::ToolCall,
        mode: HookMode::Veto,
        function: None,
        placed_by: None,
    };
    install(
        &state,
        &root.path().join("hook"),
        1,
        &attachment,
        r#"swage.provide.hook("tool_call", async () => {
            await swage.complete({ messages: [{ role: "user", content: "hold" }] });
            return { action: "continue" };
        });"#,
    )
    .await;
    state
        .plugins
        .set_enablement("call-guard", None, true, None)
        .await
        .unwrap();
    let graph = graph(&state, attachment).await;
    let config = state.active_config();
    let context = slot_context(Some(session.id), &session.agent_id, root.path());
    let stop = CancellationToken::new();
    let turn_id = Uuid::new_v4();
    let hooks = hooks_for_turn(
        &state,
        &graph,
        HookPoint::ToolCall,
        &context,
        &HookTurn {
            topic_id: Some(topic.id),
            config: &config,
            turn_id: Some(turn_id),
            provider: &provider,
            stop: Some(&TurnStop::current(&stop)),
        },
    )
    .await;
    let (_, slot) = &hooks.attached[0];
    tokio::select! {
        _ = slot.hook(
            "tool_call",
            HookMode::Veto,
            json!({ "name": "read_file", "arguments": {} }),
        ) => panic!("the hook waits on its host call"),
        () = busy.started.notified() => {}
    }
    // The gateway's shutdown drains plugin invocations; the dropped hook's
    // record is in once the drain ends.
    state.plugin_invocations.stop();
    tokio::time::timeout(Duration::from_secs(10), state.plugin_invocations.drained())
        .await
        .expect("the drain ends");
    let failed = storage
        .list_audit_events_by_session(session.id)
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.event_kind == "plugin_hook_failed")
        .expect("the dropped hook is recorded");
    assert_eq!(failed.entity_id, "call-guard");
    assert_eq!(failed.metadata["point"], "tool_call");
    assert_eq!(failed.metadata["turn_id"], json!(turn_id));
    assert_eq!(
        failed.metadata["reason"],
        "the call it served was stopped before the hook came to an outcome"
    );
}
