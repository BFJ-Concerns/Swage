//! The hooks at `turn_end` are told of every turn the hooks at `turn_start`
//! were told of, however it ended.

use swage_protocol::client::turn_graph::{
    HookAttachment, HookMode, HookPoint, RevisionActivation, StepFiller, TurnGraph,
};
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::NewThread;
use swage_storage::store::{SessionStore, ThreadStore, TopicStore};
use tokio::sync::Notify;

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::EmptyPendingProvider;

/// A gateway whose turn graph attaches a `turn_end` hook that answers with
/// an action no hook may give, naming the turn and the state it was handed,
/// and the model it reads where the turn has one, so the audit trail keeps
/// what the hook was told; and an inbound hook that vetoes the message
/// `Veto me`.
async fn gateway_with_end_hook(
    root: &std::path::Path,
    provider: Arc<dyn LlmProvider>,
) -> (Arc<AppState>, Uuid) {
    gateway_with_end_hook_under(root, provider, swage_config::ResolvedConfig::default()).await
}

/// [`gateway_with_end_hook`] running under `config`.
async fn gateway_with_end_hook_under(
    root: &std::path::Path,
    provider: Arc<dyn LlmProvider>,
    config: swage_config::ResolvedConfig,
) -> (Arc<AppState>, Uuid) {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    gateway_with_end_hook_on(root, provider, config, storage).await
}

async fn gateway_for_hooks(
    root: &std::path::Path,
    provider: Arc<dyn LlmProvider>,
    config: swage_config::ResolvedConfig,
    storage: Arc<swage_storage::SqliteStorage>,
) -> (Arc<AppState>, Uuid) {
    let topic = storage.general_scope().await.unwrap();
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
    let state = Arc::new(AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        provider,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.join("home"),
    ));
    (state, session.id)
}

async fn gateway_with_end_hook_on(
    root: &std::path::Path,
    provider: Arc<dyn LlmProvider>,
    config: swage_config::ResolvedConfig,
    storage: Arc<swage_storage::SqliteStorage>,
) -> (Arc<AppState>, Uuid) {
    let (state, session_id) = gateway_for_hooks(root, provider, config, storage).await;
    attach_end_hook(
        &state,
        root,
        r#"const model = await swage.model().then(({ model }) => ` on ${model}`, () => "");
            return { action: `ended ${event.turnId} ${event.state}${model}` };"#,
    )
    .await;
    (state, session_id)
}

/// Attach a `turn_end` hook that runs `body` on its `event`, and an inbound
/// hook that vetoes the message `Veto me`.
async fn attach_end_hook(state: &AppState, root: &std::path::Path, body: &str) {
    let package = root.join("end-hook");
    std::fs::create_dir(&package).unwrap();
    std::fs::write(
        package.join("plugin.toml"),
        "name = \"end-hook\"\nversion = \"1\"\ndescription = \"Reports each turn's end.\"\nscript = \"plugin.js\"\ngrants = [\"model\"]\n[[provides.hooks]]\npoint = \"turn_end\"\nmode = \"observe\"\n[[provides.hooks]]\npoint = \"message_inbound\"\nmode = \"veto\"\n",
    )
    .unwrap();
    std::fs::write(
        package.join("plugin.js"),
        format!(
            r#"swage.provide.hook("turn_end", async (event) => {{ {body} }});
        swage.provide.hook("message_inbound", (event) =>
            event.content === "Veto me" ? {{ action: "veto", reason: "not this one" }} : {{ action: "continue" }});"#
        ),
    )
    .unwrap();
    state.plugins.install(&package, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("end-hook", None, true, None)
        .await
        .unwrap();
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    graph.hooks = vec![
        HookAttachment {
            plugin: "end-hook".into(),
            point: HookPoint::MessageInbound,
            mode: HookMode::Veto,
            function: None,
            placed_by: None,
        },
        HookAttachment {
            plugin: "end-hook".into(),
            point: HookPoint::TurnEnd,
            mode: HookMode::Observe,
            function: None,
            placed_by: None,
        },
    ];
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(revision.activation, RevisionActivation::Active);
}

/// The session's one turn, as recorded.
async fn only_turn(state: &AppState, session_id: Uuid) -> swage_storage::model::Turn {
    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let mut turns = state
        .storage
        .list_turns_by_thread(threads[0].id)
        .await
        .unwrap();
    assert_eq!(turns.len(), 1);
    turns.remove(0)
}

/// What the `turn_end` hook was told, read from the audit trail.
async fn told_end(state: &AppState) -> Vec<String> {
    state
        .storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| {
            event.event_kind == "plugin_hook_answer_unused" && event.metadata["point"] == "turn_end"
        })
        .filter_map(|event| event.metadata["problem"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_the_person_stopped_is_told_to_the_end_hook() {
    let root = tempfile::tempdir().unwrap();
    let stream_polled = Arc::new(Notify::new());
    let (state, session_id) = gateway_with_end_hook(
        root.path(),
        Arc::new(EmptyPendingProvider {
            stream_polled: Arc::clone(&stream_polled),
        }),
    )
    .await;
    let (tx, _rx) = mpsc::unbounded_channel();
    let turn_state = Arc::clone(&state);
    let handle = tokio::spawn(async move {
        process_turn(
            &turn_state,
            session_id,
            None,
            "Hi".to_string(),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });
    stream_polled.notified().await;
    cancel_turn(&state, session_id).await.unwrap();
    handle.await.unwrap().unwrap();

    let turn = only_turn(&state, session_id).await;
    assert_eq!(turn.state, TurnState::Cancelled);
    let told = told_end(&state).await;
    let expected = format!("ended {} cancelled", turn.id);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains(&expected), "{told:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_that_ended_before_its_agent_ran_is_told_to_the_end_hook() {
    let root = tempfile::tempdir().unwrap();
    let (state, session_id) = gateway_with_end_hook(
        root.path(),
        Arc::new(crate::test_support::MockProvider::new(Vec::new())),
    )
    .await;
    // An effort the session cannot hold ends the turn after its start was
    // told and before its agent runs.
    state
        .storage
        .set_session_metadata_key(session_id, "effort", serde_json::json!("unbounded"))
        .await
        .unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    let result = process_turn(
        &state,
        session_id,
        None,
        "Hi".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await;
    assert!(
        matches!(&result, Err(GatewayError::ConfigError(message)) if message.contains("session effort")),
        "{result:?}"
    );

    let turn = only_turn(&state, session_id).await;
    assert_eq!(turn.state, TurnState::Failed);
    let told = told_end(&state).await;
    let expected = format!("ended {} failed", turn.id);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains(&expected), "{told:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn end_hooks_wait_for_deferred_settlement() {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let (state, session_id) = gateway_with_end_hook_on(
        root.path(),
        Arc::new(crate::test_support::MockProvider::new(Vec::new())),
        swage_config::ResolvedConfig::default(),
        storage.clone(),
    )
    .await;
    storage
        .set_session_metadata_key(session_id, "effort", serde_json::json!("unbounded"))
        .await
        .unwrap();
    storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER reject_ending BEFORE UPDATE OF state ON turns
                 WHEN NEW.state = 'failed'
                 BEGIN SELECT RAISE(ABORT, 'injected terminal write failure'); END;",
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let result = process_turn(
        &state,
        session_id,
        None,
        "Hi".to_string(),
        mpsc::unbounded_channel().0,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await;
    assert!(result.is_err());
    let turn = only_turn(&state, session_id).await;
    assert!(!turn.state.is_terminal());
    assert!(state.session_is_occupied(session_id).await);
    assert!(told_end(&state).await.is_empty());

    storage
        .with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER reject_ending")?;
            Ok(())
        })
        .await
        .unwrap();
    let told = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let told = told_end(&state).await;
            if !told.is_empty() {
                break told;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the retained hooks are told after storage recovers");
    assert_eq!(only_turn(&state, session_id).await.state, TurnState::Failed);
    assert!(!state.session_is_occupied(session_id).await);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains(&format!("ended {} failed", turn.id)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_an_inbound_hook_vetoed_is_told_to_the_end_hook() {
    let root = tempfile::tempdir().unwrap();
    let (state, session_id) = gateway_with_end_hook(
        root.path(),
        Arc::new(crate::test_support::MockProvider::new(Vec::new())),
    )
    .await;
    let (tx, _rx) = mpsc::unbounded_channel();
    let result = process_turn(
        &state,
        session_id,
        None,
        "Veto me".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await;
    assert!(result.is_err(), "the veto refuses the message: {result:?}");

    let turn = only_turn(&state, session_id).await;
    assert_eq!(turn.state, TurnState::Failed);
    let told = told_end(&state).await;
    let expected = format!("ended {} failed", turn.id);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains(&expected), "{told:?}");
}

/// Each queued message an inbound hook vetoes takes a failed turn of its
/// own, and the end hook is told of every turn the batch ended in: the
/// refused messages' turns and the one the batch ran or ended on.
#[tokio::test(flavor = "multi_thread")]
async fn every_turn_a_queued_batch_ends_in_is_told_to_the_end_hook() {
    for batch in [["Veto me", "Veto me"], ["Veto me", "Run me"]] {
        let root = tempfile::tempdir().unwrap();
        let (state, session_id) = gateway_with_end_hook(
            root.path(),
            Arc::new(crate::test_support::MockProvider::new(
                crate::test_support::provider_witness_chunks(),
            )),
        )
        .await;
        let thread = crate::thread_selection::resolve_thread_for_session(
            state.storage.as_ref(),
            session_id,
            None,
        )
        .await
        .unwrap();
        state
            .occupy_session(session_id, tokio_util::sync::CancellationToken::new())
            .await;
        for text in batch {
            crate::turn_queue::queue_input(
                &state,
                session_id,
                thread.id,
                TurnInput::text(text),
                None,
            )
            .await
            .expect("queued");
        }
        state.vacate_session(session_id).await;
        let _ = crate::turn_queue::drain_queue(&state, session_id).await;

        let turns = state.storage.list_turns_by_thread(thread.id).await.unwrap();
        assert_eq!(turns.len(), 2, "{batch:?}: {turns:?}");
        let told = told_end(&state).await;
        assert_eq!(told.len(), 2, "{batch:?}: {told:?}");
        // What the record says of each telling names the turn it told of.
        let recorded: Vec<(serde_json::Value, String)> = state
            .storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| {
                event.event_kind == "plugin_hook_answer_unused"
                    && event.metadata["point"] == "turn_end"
            })
            .map(|event| {
                (
                    event.metadata["turn_id"].clone(),
                    event.metadata["problem"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        for (turn_id, problem) in &recorded {
            let named = turn_id.as_str().expect("the record names a turn");
            assert!(
                problem.contains(&format!("ended {named} ")),
                "{batch:?}: recorded against {named}, told {problem}"
            );
        }
        for turn in &turns {
            assert!(turn.state.is_terminal(), "{batch:?}: {turn:?}");
            let expected = format!(
                "ended {} {}",
                turn.id,
                serde_json::to_value(&turn.state).unwrap().as_str().unwrap()
            );
            assert!(
                told.iter().any(|said| said.contains(&expected)),
                "{batch:?}: {expected} in {told:?}"
            );
        }
    }
}

/// Drop a registered delegated child, whose turn stands in `child_state`
/// on a processing thread, as its stopped parent's tool call is dropped, and
/// wait for the registration's cleanup to free its session. Returns the
/// child's turn and thread.
async fn drop_registered_child(
    state: &Arc<AppState>,
    session_id: Uuid,
    child_state: TurnState,
) -> (swage_storage::model::Turn, Uuid) {
    let thread_id = state.storage.list_by_session(session_id).await.unwrap()[0].id;
    state
        .storage
        .update_state(thread_id, swage_storage::ThreadState::Processing)
        .await
        .unwrap();
    let turn = state
        .storage
        .create_turn(swage_storage::NewTurn {
            thread_id,
            agent_id: "gateway".into(),
            state: TurnState::Processing,
            user_input: Some("Delegated request".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    if child_state != TurnState::Processing {
        state
            .storage
            .update_turn_state(turn.id, child_state)
            .await
            .unwrap();
    }
    let (started, started_rx) = tokio::sync::oneshot::channel();
    started
        .send(swage_agent::ChildStart {
            child: swage_agent::DetachedDelegation {
                delegate_message_id: Uuid::new_v4(),
                child_session_id: session_id,
                child_thread_id: thread_id,
                target_agent_id: "gateway".into(),
                child_turn_id: turn.id,
                status: None,
                status_as_of: None,
                error_message: None,
            },
            registered: tokio::sync::oneshot::channel().0,
        })
        .ok()
        .unwrap();
    let tracking = {
        let state = Arc::clone(state);
        tokio::spawn(async move {
            let execution = Box::pin(std::future::pending::<
                Result<swage_storage::AgentMessage, swage_agent::AgentError>,
            >());
            super::delegation::track_delegated_session(
                &state,
                tokio_util::sync::CancellationToken::new(),
                tokio_util::sync::CancellationToken::new(),
                tokio_util::sync::CancellationToken::new(),
                Default::default(),
                tokio::sync::mpsc::unbounded_channel().1,
                started_rx,
                None,
                None,
                execution,
            )
            .await
        })
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !state.session_is_occupied(session_id).await {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the child registers as running");
    tracking.abort();
    let _ = tracking.await;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while state.session_is_occupied(session_id).await {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the registration's cleanup frees the child's session");
    (turn, thread_id)
}

/// A delegated child dropped with its stopped parent's tool call while it
/// runs is recorded cancelled by its registration, its end hook is told so
/// once, and its thread takes the next message.
#[tokio::test(flavor = "multi_thread")]
async fn a_delegated_child_dropped_with_its_parent_is_told_to_the_end_hook() {
    let root = tempfile::tempdir().unwrap();
    let (state, session_id) = gateway_with_end_hook(
        root.path(),
        Arc::new(crate::test_support::MockProvider::new(Vec::new())),
    )
    .await;
    let (turn, thread_id) = drop_registered_child(&state, session_id, TurnState::Processing).await;

    let told = told_end(&state).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(
        told[0].contains(&format!("ended {} cancelled", turn.id)),
        "{told:?}"
    );
    state
        .storage
        .update_state(thread_id, swage_storage::ThreadState::Processing)
        .await
        .expect("the child's thread takes its next turn");
}

/// A delegated child that settled its own turn and was dropped before its
/// executor told its end hook has the hook told by its registration, once.
#[tokio::test(flavor = "multi_thread")]
async fn a_settled_child_dropped_before_its_telling_is_told_to_the_end_hook() {
    let root = tempfile::tempdir().unwrap();
    let (state, session_id) = gateway_with_end_hook(
        root.path(),
        Arc::new(crate::test_support::MockProvider::new(Vec::new())),
    )
    .await;
    let (turn, thread_id) = drop_registered_child(&state, session_id, TurnState::Completed).await;

    let told = told_end(&state).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(
        told[0].contains(&format!("ended {} completed", turn.id)),
        "{told:?}"
    );
    assert_eq!(
        state
            .storage
            .get_turn(turn.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        TurnState::Completed,
        "the child's own ending stands"
    );
    state
        .storage
        .update_state(thread_id, swage_storage::ThreadState::Processing)
        .await
        .expect("the child's thread takes its next turn");
}

/// A configuration whose catalogue serves `first`, its default, `second`
/// and `third`.
fn three_model_config() -> swage_config::ResolvedConfig {
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    config
        .providers
        .entries
        .insert("local".into(), Default::default());
    config.models.default = "first".into();
    for key in ["first", "second", "third"] {
        config.models.entries.insert(
            key.into(),
            swage_config::ModelEndpointConfig {
                provider_id: "local".into(),
                model_id: format!("{key}-upstream"),
                ..Default::default()
            },
        );
    }
    config
}

/// End hooks resolved for a turn after it ended run under the model its
/// conversation selected, as the turn's own did.
#[tokio::test(flavor = "multi_thread")]
async fn end_hooks_resolved_after_a_turn_ended_read_its_conversations_model() {
    let root = tempfile::tempdir().unwrap();
    let (state, session_id) = gateway_with_end_hook_under(
        root.path(),
        Arc::new(crate::test_support::MockProvider::new(Vec::new())),
        three_model_config(),
    )
    .await;
    state
        .storage
        .set_session_selected_model(session_id, Some("second".into()))
        .await
        .unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    let result = process_turn(
        &state,
        session_id,
        None,
        "Veto me".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await;
    assert!(result.is_err(), "the veto refuses the message: {result:?}");
    let turn = only_turn(&state, session_id).await;

    tell_turn_end(&state, session_id, turn.id, None, None).await;

    let told = told_end(&state).await;
    let expected = format!("ended {} failed on second", turn.id);
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(told.iter().all(|said| said.contains(&expected)), "{told:?}");
}

/// A turn whose pass holds its end keeps the end hooks it resolved, and
/// the pass tells those: under the model the turn ran with, not one chosen
/// since.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_turn_end_tells_the_hooks_the_turn_resolved() {
    let root = tempfile::tempdir().unwrap();
    let (state, session_id) = gateway_with_end_hook_under(
        root.path(),
        Arc::new(crate::test_support::MockProvider::new(
            crate::test_support::provider_witness_chunks(),
        )),
        three_model_config(),
    )
    .await;
    let session = state
        .storage
        .set_session_selected_model(session_id, Some("second".into()))
        .await
        .unwrap();
    let turn_id = crate::automated_turn::create_placeholder_turn(
        &state,
        session_id,
        &session.agent_id,
        "Run me",
    )
    .await
    .unwrap();
    let held = HeldTurnEnd::default();
    let _ = crate::automated_turn::run_placeholder_turn(
        &state,
        session_id,
        TurnInput::text("Run me").with_turn_end_held(held.clone()),
        turn_id,
    )
    .await;
    assert!(
        told_end(&state).await.is_empty(),
        "the turn leaves its end to the pass"
    );
    state
        .storage
        .set_session_selected_model(session_id, None)
        .await
        .unwrap();

    let graph = state.turn_graph.served(Some(session.topic_id)).await;
    held.tell(&state, session_id, turn_id, graph, ModelFrom::Session)
        .await;

    let told = told_end(&state).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(
        told[0].contains(&format!("ended {turn_id} completed on second\"")),
        "{told:?}"
    );
}

/// A pass whose turn ended before it resolved its end hooks has them told on
/// the model its turn would have run on, whatever model its session holds:
/// the configured one, or that of the conversation the pass follows.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_turn_end_nothing_was_kept_in_is_told_on_the_passs_model() {
    let root = tempfile::tempdir().unwrap();
    let (state, session_id) = gateway_with_end_hook_under(
        root.path(),
        Arc::new(crate::test_support::MockProvider::new(Vec::new())),
        three_model_config(),
    )
    .await;
    let session = state
        .storage
        .set_session_selected_model(session_id, Some("second".into()))
        .await
        .unwrap();
    let turn_id = crate::automated_turn::create_placeholder_turn(
        &state,
        session_id,
        &session.agent_id,
        "Run me",
    )
    .await
    .unwrap();
    state
        .storage
        .update_turn_state(turn_id, TurnState::Failed)
        .await
        .unwrap();

    let followed = state
        .storage
        .create_session(new_session(session.topic_id))
        .await
        .unwrap();
    state
        .storage
        .set_session_selected_model(followed.id, Some("third".into()))
        .await
        .unwrap();

    for model_from in [
        ModelFrom::AgentConfiguration,
        ModelFrom::Conversation(followed.id),
    ] {
        let graph = state.turn_graph.served(Some(session.topic_id)).await;
        HeldTurnEnd::default()
            .tell(&state, session_id, turn_id, graph, model_from)
            .await;
    }

    let told = told_end(&state).await;
    assert_eq!(told.len(), 2, "{told:?}");
    for model in ["first", "third"] {
        let expected = format!("ended {turn_id} failed on {model}\"");
        assert!(told.iter().any(|said| said.contains(&expected)), "{told:?}");
    }
}

/// Hold the first completion before it leaves. The end hook's request
/// goes straight through, witnessing that the endpoint is reachable.
#[derive(Debug, Default)]
struct HoldFirstCompletion {
    withdrawal: std::sync::OnceLock<Option<CancellationToken>>,
    started: Notify,
    release: Notify,
}

#[async_trait::async_trait]
impl swage_provider::CallWrapper for HoldFirstCompletion {
    async fn before_send(
        &self,
        _: swage_provider::OutgoingCall,
    ) -> Result<swage_provider::Admitted, swage_provider::CallStopped> {
        if self
            .withdrawal
            .set(swage_provider::withdrawal::current())
            .is_ok()
        {
            self.started.notify_one();
            self.release.notified().await;
        }
        Ok(swage_provider::Admitted::default())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_withdraws_plugin_completions_before_recording_questions() {
    for hook in [true, false] {
        tokio::time::timeout(
            std::time::Duration::from_secs(15),
            stop_plugin_completion(hook),
        )
        .await
        .expect("the plugin request and Stop must both settle");
    }
}

async fn stop_plugin_completion(hook: bool) {
    use crate::test_support::spawn_rejecting_capture_endpoint;
    use swage_protocol::client::turn_graph::TurnSlot;
    use swage_provider::{ProviderConfig, openai::OpenAiProvider};

    let (url, received) = spawn_rejecting_capture_endpoint("/v1/chat/completions").await;
    let wrapper = Arc::new(HoldFirstCompletion::default());
    let provider = OpenAiProvider::from_config(
        ProviderConfig::new("", "test-model", &url).with_call_wrapper(Some(wrapper.clone())),
    );
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let (state, session_id) = gateway_for_hooks(
        root.path(),
        Arc::new(provider),
        swage_config::ResolvedConfig::default(),
        storage,
    )
    .await;
    let package = root.path().join("probe");
    std::fs::create_dir(&package).unwrap();
    std::fs::write(
        package.join("plugin.toml"),
        r#"
        name = "probe"
        version = "1"
        description = "Makes a completion at the selected point and when the turn ends."
        script = "plugin.js"
        grants = ["model"]
        [[provides.hooks]]
        point = "turn_start"
        mode = "observe"
        [[provides.hooks]]
        point = "turn_end"
        mode = "observe"
        [[provides.slots]]
        name = "context_program"
    "#,
    )
    .unwrap();
    std::fs::write(package.join("plugin.js"), r#"
        const ask = content => swage.complete({ messages: [{ role: "user", content }] }).catch(() => {});
        swage.provide.hook("turn_start", async () => { await ask("start"); });
        swage.provide.hook("turn_end", async () => { await ask("end"); });
        swage.provide.slot("context_program", async input => {
            await ask("context");
            return { messages: input.elements.flatMap(element => element.messages) };
        });
    "#).unwrap();
    state.plugins.install(&package, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("probe", None, true, None)
        .await
        .unwrap();
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = if !hook && step.slot == TurnSlot::ContextProgram {
            StepFiller::Plugin {
                name: "probe".into(),
            }
        } else {
            StepFiller::Builtin
        };
    }
    let observe = |point| HookAttachment {
        plugin: "probe".into(),
        point,
        mode: HookMode::Observe,
        function: None,
        placed_by: None,
    };
    graph.hooks = vec![observe(HookPoint::TurnEnd)];
    if hook {
        graph.hooks.push(observe(HookPoint::TurnStart));
    }
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{revision:?}"
    );
    let (tx, _rx) = mpsc::unbounded_channel();
    let running = state.clone();
    let mut turn = tokio::spawn(async move {
        process_turn(
            &running,
            session_id,
            None,
            "Hello".to_owned(),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });
    tokio::select! {
        () = wrapper.started.notified() => {}
        result = &mut turn => panic!("turn ended before the wrapper ran: {result:?}"),
    }
    let id = state
        .turn_ownership
        .session(session_id)
        .stop(crate::turn::STOPPED_BY_PERSON.into(), async |_| {
            // Execution is still live until this callback returns.
            wrapper.release.notify_one();
            loop {
                if let Some(event) = state
                    .storage
                    .list_audit_events()
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|e| e.event_kind == "plugin_completion")
                {
                    assert!(
                        received.lock().unwrap().is_empty(),
                        "request left during Stop"
                    );
                    assert_eq!(event.metadata["outcome"], "interrupted");
                    let token = wrapper.withdrawal.get().unwrap().as_ref().expect(
                        "the transport must observe withdrawal independently of the plugin task",
                    );
                    assert!(token.is_cancelled());
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    let result = turn.await.unwrap();
    assert_eq!(
        state.storage.get_turn(id).await.unwrap().unwrap().state,
        TurnState::Cancelled,
        "{result:?}"
    );
    let sent = received.lock().unwrap();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["messages"][0]["content"], "end");
}

/// Answers a turn, and never answers a plugin's own completion.
struct SilentToPlugins {
    turns: crate::test_support::MockProvider,
    asked: Notify,
}

#[async_trait::async_trait]
impl LlmProvider for SilentToPlugins {
    fn model_id(&self) -> &str {
        self.turns.model_id()
    }

    async fn complete(
        &self,
        _: swage_core::CompletionRequest,
    ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
        self.asked.notify_one();
        std::future::pending().await
    }

    async fn complete_with_tools(
        &self,
        request: swage_core::ToolCompletionRequest,
    ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
        self.turns.complete_with_tools(request).await
    }

    fn stream(
        &self,
        request: swage_core::CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>> {
        self.turns.stream(request)
    }
}

/// A turn is over once its end hooks have run, and a Stop leaves them
/// running. A conversation deleted meanwhile ends them.
#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_conversation_ends_a_hook_still_running_after_its_turn() {
    let bound = std::time::Duration::from_secs(10);
    let root = tempfile::tempdir().unwrap();
    let provider = Arc::new(SilentToPlugins {
        turns: crate::test_support::MockProvider::new(
            crate::test_support::provider_witness_chunks(),
        ),
        asked: Notify::new(),
    });
    let (state, session_id) = gateway_for_hooks(
        root.path(),
        provider.clone(),
        swage_config::ResolvedConfig::default(),
        Arc::new(swage_storage::SqliteStorage::in_memory().unwrap()),
    )
    .await;
    attach_end_hook(
        &state,
        root.path(),
        r#"await swage.complete({ messages: [{ role: "user", content: event.turnId }] });"#,
    )
    .await;
    let running = Arc::clone(&state);
    let turn = tokio::spawn(async move {
        process_turn(
            &running,
            session_id,
            None,
            "Hi".to_string(),
            mpsc::unbounded_channel().0,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });
    tokio::time::timeout(bound, provider.asked.notified())
        .await
        .expect("the end hook asks the model");
    assert!(!turn.is_finished());

    tokio::time::timeout(
        bound,
        crate::removal::delete_conversation(
            &state,
            session_id,
            &crate::config_change::RouteCaller::PERSON,
        ),
    )
    .await
    .expect("the deletion does not wait for the hook's model")
    .unwrap();

    tokio::time::timeout(bound, turn)
        .await
        .expect("the turn is over")
        .unwrap()
        .unwrap();
    assert!(
        state
            .storage
            .get_session(session_id)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn end_hook_completions_settle_the_turn_cost_after_the_reply() {
    use swage_core::{StreamChunk, TokenUsage};
    for (held, fails, expected) in [
        (false, false, Some(13)),
        (true, false, Some(13)),
        (false, true, None),
    ] {
        let root = tempfile::tempdir().unwrap();
        let mut chunks = crate::test_support::provider_witness_chunks();
        chunks.insert(1, StreamChunk::Usage(TokenUsage::new(9, 2)));
        let provider = if fails {
            crate::test_support::MockProvider::with_failing_completions(chunks)
        } else {
            crate::test_support::MockProvider::new(chunks)
        };
        let (state, session_id) = priced_gateway(root.path(), Arc::new(provider)).await;
        let session = state
            .storage
            .get_session(session_id)
            .await
            .unwrap()
            .unwrap();
        let turn_id = crate::automated_turn::create_placeholder_turn(
            &state,
            session_id,
            &session.agent_id,
            "Run me",
        )
        .await
        .unwrap();
        let end = HeldTurnEnd::default();
        let mut input = TurnInput::text("Run me");
        if held {
            input = input.with_turn_end_held(end.clone());
        }
        crate::automated_turn::run_placeholder_turn(&state, session_id, input, turn_id)
            .await
            .unwrap();
        if held {
            assert_eq!(
                state
                    .storage
                    .get_turn(turn_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .cost_microcents,
                None
            );
            let graph = state.turn_graph.served(Some(session.topic_id)).await;
            end.tell(&state, session_id, turn_id, graph, ModelFrom::Session)
                .await;
        }
        let turn = settled(&state, turn_id).await;
        assert_eq!(turn.state, TurnState::Completed);
        assert_eq!(turn.cost_microcents, expected, "held={held} fails={fails}");
        assert_eq!(
            turn.known_cost_microcents,
            Some(expected.unwrap_or(11)),
            "the reply's own cost is known either way"
        );
    }
}

/// [`recording_gateway`], whose `turn_end` hook asks the model something.
async fn priced_gateway(
    root: &std::path::Path,
    provider: Arc<dyn LlmProvider>,
) -> (Arc<AppState>, Uuid) {
    let (state, session_id) = recording_gateway(root, provider).await;
    attach_end_hook(
        &state,
        root,
        r#"await swage.complete({ messages: [{ role: "user", content: event.turnId }] });"#,
    )
    .await;
    (state, session_id)
}

/// A gateway that records its model calls and charges a microcent a token.
async fn recording_gateway(
    root: &std::path::Path,
    provider: Arc<dyn LlmProvider>,
) -> (Arc<AppState>, Uuid) {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let mut config = three_model_config();
    for name in ["first-upstream", "mock-model"] {
        config.runtime.pricing.models.insert(
            name.into(),
            swage_config::ModelPricing {
                input_price_per_mtok: 1_000_000,
                output_price_per_mtok: 1_000_000,
                ..Default::default()
            },
        );
    }
    let recording = crate::completion_record::RecordingProvider::new(
        provider,
        storage.clone(),
        crate::secret::SecretManager::new(storage.clone()),
    );
    gateway_for_hooks(root, Arc::new(recording), config, storage).await
}

/// The turn, once nothing more can be charged to it.
async fn settled(state: &AppState, turn_id: Uuid) -> swage_storage::model::Turn {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while crate::completion_record::turn_cost::pending(turn_id) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the turn's cost settles");
    state.storage.get_turn(turn_id).await.unwrap().unwrap()
}

/// Begins a reply, reports what it has used and goes no further. Each other
/// completion waits for a permit and uses two tokens.
struct StallsMidReply {
    replying: Notify,
    completing: Notify,
    completions: tokio::sync::Semaphore,
}

impl StallsMidReply {
    fn new(completions: usize) -> Arc<Self> {
        Arc::new(Self {
            replying: Notify::new(),
            completing: Notify::new(),
            completions: tokio::sync::Semaphore::new(completions),
        })
    }
}

#[async_trait::async_trait]
impl LlmProvider for StallsMidReply {
    fn model_id(&self) -> &str {
        "mock-model"
    }

    async fn complete(
        &self,
        request: swage_core::CompletionRequest,
    ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
        self.completing.notify_one();
        self.completions.acquire().await.unwrap().forget();
        crate::test_support::MockProvider::new(Vec::new())
            .complete(request)
            .await
    }

    async fn complete_with_tools(
        &self,
        request: swage_core::ToolCompletionRequest,
    ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
        crate::test_support::MockProvider::new(Vec::new())
            .complete_with_tools(request)
            .await
    }

    fn stream(
        &self,
        _: swage_core::CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>> {
        use futures::StreamExt;
        self.replying.notify_one();
        Box::pin(
            futures::stream::iter([
                swage_core::StreamChunk::Usage(swage_core::TokenUsage::new(9, 2)),
                swage_core::StreamChunk::Delta {
                    content: "Half an ans".into(),
                },
            ])
            .chain(futures::stream::pending()),
        )
    }
}

async fn turn_context(
    state: &AppState,
    turn_id: Uuid,
) -> swage_protocol::client::context::TurnContextResponse {
    use axum::response::IntoResponse;
    let response = crate::handlers::turns::get_turn_context(
        axum::extract::State(state.clone()),
        crate::error::Path(turn_id),
    )
    .await
    .unwrap()
    .into_response();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// A stopped turn is charged for the reply it had begun and for what its end
/// hook then asks a model, and its context says the figure is still to come
/// until the hook has finished.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_turn_is_charged_what_its_reply_had_told_of_and_its_end_hook() {
    let root = tempfile::tempdir().unwrap();
    let provider = StallsMidReply::new(0);
    let (state, session_id) = priced_gateway(root.path(), provider.clone()).await;
    let handle = tokio::spawn({
        let state = Arc::clone(&state);
        async move {
            process_turn(
                &state,
                session_id,
                None,
                "Hi".to_string(),
                mpsc::unbounded_channel().0,
                Arc::new(Mutex::new(SubscriptionState::new(true))),
                None,
            )
            .await
        }
    });
    provider.replying.notified().await;
    // The reply's own words have reached the turn once a view is shown them.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    cancel_turn(&state, session_id).await.unwrap();
    provider.completing.notified().await;

    let turn_id = only_turn(&state, session_id).await.id;
    let context = turn_context(&state, turn_id).await;
    assert!(!context.running);
    assert!(context.cost_pending);
    assert_eq!(context.cost_microcents, None);

    provider.completions.add_permits(1);
    handle.await.unwrap().unwrap();
    let turn = settled(&state, turn_id).await;
    assert_eq!(turn.state, TurnState::Cancelled);
    // The reply was cut short, so what it had reported is the least it cost.
    assert_eq!(turn.cost_microcents, None);
    assert_eq!(turn.known_cost_microcents, Some(13));
    let context = turn_context(&state, turn_id).await;
    assert!(!context.cost_pending);
    assert_eq!(context.cost_microcents, None);
    assert_eq!(context.known_cost_microcents, Some(13));
}

/// A turn that failed before it resolved its hooks is charged for what they
/// do once they are told.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_that_failed_early_is_charged_for_its_end_hook() {
    let root = tempfile::tempdir().unwrap();
    let (state, session_id) = priced_gateway(root.path(), StallsMidReply::new(1)).await;
    state
        .storage
        .set_session_metadata_key(session_id, "effort", serde_json::json!("unbounded"))
        .await
        .unwrap();
    process_turn(
        &state,
        session_id,
        None,
        "Hi".to_string(),
        mpsc::unbounded_channel().0,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap_err();

    let turn_id = only_turn(&state, session_id).await.id;
    let turn = settled(&state, turn_id).await;
    assert_eq!(turn.state, TurnState::Failed);
    assert_eq!(turn.cost_microcents, Some(2));
}

/// A helper is charged for its end hook though its parent was stopped and
/// waits for neither.
#[tokio::test(flavor = "multi_thread")]
async fn a_child_dropped_with_its_parent_is_charged_for_its_end_hook() {
    for child_state in [TurnState::Processing, TurnState::Completed] {
        let root = tempfile::tempdir().unwrap();
        let (state, session_id) = priced_gateway(root.path(), StallsMidReply::new(1)).await;
        let (turn, _) = drop_registered_child(&state, session_id, child_state.clone()).await;
        let turn = settled(&state, turn.id).await;
        assert_eq!(turn.cost_microcents, Some(2), "{child_state:?}");
    }
}

/// A turn the gateway stopped under keeps what its recorded calls are known
/// to have cost, those an installed program told of included, as part of a
/// cost that is not known whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_the_gateway_stopped_under_keeps_its_known_cost() {
    let root = tempfile::tempdir().unwrap();
    let (state, session_id) = priced_gateway(root.path(), StallsMidReply::new(0)).await;
    let thread_id = state.storage.list_by_session(session_id).await.unwrap()[0].id;
    let turn = state
        .storage
        .create_turn(swage_storage::NewTurn {
            thread_id,
            agent_id: "gateway".into(),
            state: TurnState::Processing,
            user_input: Some("Hi".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let told = |call_id, input, output| swage_storage::PromptCacheObservation {
        call_id,
        observed_at: chrono::Utc::now(),
        provider_id: "plan".into(),
        model: "mock-model".into(),
        session_id: Some(session_id),
        turn_id: Some(turn.id),
        input_tokens: Some(input),
        cache_read_tokens: None,
        cache_write_tokens: None,
        cache_write_long_tokens: None,
        output_tokens: Some(output),
        verdict: swage_protocol::hosting::PromptCacheVerdict::Unreported,
        changed_at: None,
        wait_ms: None,
        expected_tokens: None,
        stated_lifetime_seconds: None,
    };
    state
        .storage
        .record_prompt_cache_observation(told(Uuid::new_v4(), 30, 5))
        .await
        .unwrap();
    let own = Uuid::new_v4();
    let id = own.to_string();
    state
        .storage
        .record_model_call(
            swage_storage::NewAuditEvent {
                id: id.clone(),
                session_id: Some(session_id),
                entity_kind: "completion".into(),
                entity_id: id,
                event_kind: "completion".into(),
                summary: "Reply".into(),
                metadata: serde_json::json!({}),
            },
            swage_storage::NewModelCall {
                turn_id: Some(turn.id),
                input_tokens: Some(9),
                output_tokens: Some(2),
                ..swage_storage::fixtures::new_model_call("mock-model", "finished")
            },
            Some(told(own, 9, 2)),
            vec![],
        )
        .await
        .unwrap();
    crate::shutdown::recover_orphaned_turns_at_startup(&state)
        .await
        .unwrap();

    let settle = || crate::completion_record::turn_cost::settle_after_restart(&state);
    assert_eq!(settle().await.unwrap(), 1);
    let turn = state.storage.get_turn(turn.id).await.unwrap().unwrap();
    assert!(turn.state.is_terminal());
    assert_eq!(turn.cost_microcents, None);
    assert_eq!(turn.known_cost_microcents, Some(9 + 2 + 30 + 5));
    assert_eq!(settle().await.unwrap(), 0, "it is settled once");
}

/// A turn that ended before anything held its cost, as a message refused from
/// the queue does, is charged for what the hooks told of its end ask a model.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_refused_before_it_ran_is_charged_for_its_end_hook() {
    let root = tempfile::tempdir().unwrap();
    let (state, session_id) = priced_gateway(root.path(), StallsMidReply::new(1)).await;
    let session = state
        .storage
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap();
    let turn_id = crate::automated_turn::create_placeholder_turn(
        &state,
        session_id,
        &session.agent_id,
        "Refused",
    )
    .await
    .unwrap();
    state
        .storage
        .update_turn_state(turn_id, TurnState::Failed)
        .await
        .unwrap();

    tell_turn_end(&state, session_id, turn_id, None, None).await;

    let turn = settled(&state, turn_id).await;
    assert_eq!(turn.known_cost_microcents, Some(2));
    assert_eq!(turn.cost_microcents, Some(2));
}

/// While the pass a turn serves can still charge it, the turn's cost is not
/// given as final, and a call the pass then makes is in what it comes to.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_whose_pass_goes_on_after_its_reply_has_no_final_cost_until_the_pass_ends() {
    let root = tempfile::tempdir().unwrap();
    let mut chunks = crate::test_support::provider_witness_chunks();
    chunks.insert(
        1,
        swage_core::StreamChunk::Usage(swage_core::TokenUsage::new(9, 2)),
    );
    let provider = Arc::new(crate::test_support::MockProvider::new(chunks));
    let (state, session_id) = recording_gateway(root.path(), provider).await;
    let session = state
        .storage
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap();
    let turn_id = crate::automated_turn::create_placeholder_turn(
        &state,
        session_id,
        &session.agent_id,
        "Run me",
    )
    .await
    .unwrap();
    let end = HeldTurnEnd::charging(&state, turn_id);
    crate::automated_turn::run_placeholder_turn(
        &state,
        session_id,
        TurnInput::text("Run me").with_turn_end_held(end.clone()),
        turn_id,
    )
    .await
    .unwrap();

    let context = turn_context(&state, turn_id).await;
    assert!(!context.running);
    assert!(context.cost_pending, "a step of the pass is still to run");
    assert_eq!(context.cost_microcents, None);

    // What a plugin's step around the pass asks once the reply is in.
    let attribution = swage_provider::attribution::CompletionAttribution {
        session_id,
        turn_id: Some(turn_id),
    };
    swage_provider::attribution::COMPLETION_ATTRIBUTION
        .scope(
            attribution,
            state
                .active_provider()
                .complete(swage_core::CompletionRequest {
                    messages: vec![swage_core::ChatMessage::new(
                        swage_core::Role::User,
                        "And then?",
                    )],
                    model: None,
                    effort: None,
                    max_tokens: None,
                    temperature: None,
                    stop_sequences: None,
                    metadata: None,
                    tool_definitions: vec![],
                }),
        )
        .await
        .unwrap();
    let graph = state.turn_graph.served(Some(session.topic_id)).await;
    end.tell(&state, session_id, turn_id, graph, ModelFrom::Session)
        .await;

    let turn = settled(&state, turn_id).await;
    assert_eq!(turn.cost_microcents, Some(13));
    assert!(!turn_context(&state, turn_id).await.cost_pending);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_follows_a_streamed_turn_to_its_end_hook() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let received = Arc::new(AtomicUsize::new(0));
    let count = received.clone();
    let app = axum::Router::new().fallback(move || async move {
        count.fetch_add(1, Ordering::SeqCst);
        axum::http::StatusCode::UNAUTHORIZED
    });
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", socket.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    let root = tempfile::tempdir().unwrap();
    let (state, session) = gateway_for_hooks(
        root.path(),
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        Arc::new(swage_storage::SqliteStorage::in_memory().unwrap()),
    )
    .await;
    crate::settings::save_settings(
        &state,
        serde_json::from_value(serde_json::json!({
            "default_provider":"local",
            "providers":{"local":{"protocol":"openai","api":"chat_completions","base_url":url}},
            "default_model":"local:chat",
            "models":{"local:chat":{"provider_id":"local","model_id":"chat","aliases":[]}},
            "generation_presets":{}
        }))
        .unwrap(),
    )
    .await
    .unwrap();
    attach_end_hook(
        &state,
        root.path(),
        r#"
        try { await swage.complete({ messages: [{ role: "user", content: "end" }] }); }
        catch (error) { return { action: "caught " + error.message }; }
        return { action: "answered" };
    "#,
    )
    .await;
    let (tx, _rx) = mpsc::unbounded_channel();
    let _ = process_turn(
        &state,
        session,
        None,
        "Hi",
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await;
    let told = told_end(&state).await;
    assert!(told.iter().any(|why| why.contains("refused")), "{told:?}");
    assert_eq!(received.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_follows_work_an_outside_program_asked_for_to_its_end_hook() {
    use tower::ServiceExt as _;
    let (url, received) = crate::test_support::spawn_endpoint_refusing_every_key().await;
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let (state, _) = gateway_for_hooks(
        root.path(),
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        storage.clone(),
    )
    .await;
    crate::test_support::save_one_model_at(&state, &url).await;
    attach_end_hook(
        &state,
        root.path(),
        r#"
        try { await swage.complete({ messages: [{ role: "user", content: "end" }] }); }
        catch (error) { return { action: "caught " + error.message }; }
        return { action: "answered" };
    "#,
    )
    .await;
    let topic = storage.general_scope().await.unwrap();
    let response = crate::server::build_router((*state).clone())
        .oneshot(
            axum::http::Request::post("/api/messages")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::json!({
                        "topic_id": topic.id,
                        "sender_agent_id": "external",
                        "recipient_agent_id": crate::service::BUILTIN_ASSISTANT_ID,
                        "kind": "delegate",
                        "payload": { "task": "say hello" },
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::CREATED);
    let told = crate::test_support::observe_until(async || {
        let told = told_end(&state).await;
        (!told.is_empty()).then_some(told)
    })
    .await
    .expect("the end hook is told");
    assert!(told[0].contains("caught"), "{told:?}");
    assert_eq!(received.load(std::sync::atomic::Ordering::SeqCst), 1);
}
