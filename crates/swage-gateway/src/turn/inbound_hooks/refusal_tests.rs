use async_trait::async_trait;
use swage_hook::{Hook, HookRegistration};
use swage_storage::model::{NewThread, TurnState};
use swage_storage::store::{
    AuditStore, MessageStore, SessionStore, ThreadStore, TopicStore, TurnStore,
};
use tokio::sync::{Mutex, Notify, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::*;

use crate::state::AppState;
use crate::subscription::SubscriptionState;
use crate::test_support::{
    MultiRoundMockProvider, make_state_with_session, provider_witness_chunks,
};
use crate::turn::{TurnInput, cancel_turn, process_person_turn, process_turn};
use crate::websocket::ServerEvent;

/// A gateway whose turn graph attaches a plugin that vetoes every inbound
/// message, with one session on its own thread.
async fn state_with_refusing_plugin(
    root: &std::path::Path,
) -> (
    AppState,
    Arc<swage_storage::SqliteStorage>,
    swage_storage::Session,
) {
    state_with_inbound_plugin(
        root,
        "refuser",
        swage_protocol::client::turn_graph::HookMode::Veto,
        r#"swage.provide.hook("message_inbound", (event) => event.content.includes("refused") ? { action: "veto", reason: "not this one" } : { action: "continue" });"#,
    )
    .await
}

/// A gateway whose turn graph attaches the plugin `name`, running `script`,
/// at `message_inbound` in `mode`, with one session on its own thread.
pub(super) async fn state_with_inbound_plugin(
    root: &std::path::Path,
    name: &str,
    mode: swage_protocol::client::turn_graph::HookMode,
    script: &str,
) -> (
    AppState,
    Arc<swage_storage::SqliteStorage>,
    swage_storage::Session,
) {
    use swage_protocol::client::turn_graph::{
        HookAttachment, HookPoint, RevisionActivation, StepFiller, TurnGraph, TurnSlot,
    };
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let state = AppState::new_with_config_root(
        storage.clone() as Arc<dyn swage_storage::store::Storage>,
        storage.clone() as Arc<dyn TopicStore>,
        Arc::new(MultiRoundMockProvider::new(vec![
            provider_witness_chunks();
            4
        ])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.to_owned(),
    );
    let package = root.join(name);
    let provided_mode = serde_json::to_value(mode).unwrap();
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(
        package.join("plugin.toml"),
        format!("name = \"{name}\"\nversion = \"1\"\ndescription = \"Reads messages.\"\nscript = \"plugin.js\"\n[[provides.hooks]]\npoint = \"message_inbound\"\nmode = {provided_mode}\n"),
    )
    .unwrap();
    std::fs::write(package.join("plugin.js"), script).unwrap();
    state.plugins.install(&package, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement(name, None, true, None)
        .await
        .unwrap();
    let mut graph = TurnGraph::shipped();
    graph.steps.retain(|step| step.slot != TurnSlot::Succession);
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    graph.hooks.push(HookAttachment {
        function: None,
        point: HookPoint::MessageInbound,
        plugin: name.into(),
        mode,
        placed_by: None,
    });
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{revision:?}"
    );

    (state, storage, session)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_hears_the_plugins_reason_alone() {
    use crate::channel_gateway::{DevDmInboundRequest, handle_dev_dm_inbound};

    let root = tempfile::tempdir().unwrap();
    let (state, storage, _) = state_with_refusing_plugin(root.path()).await;
    let reply = handle_dev_dm_inbound(
        &state,
        DevDmInboundRequest {
            account: "account".into(),
            user_id: "person".into(),
            text: "refused".into(),
            routing: Default::default(),
        },
    )
    .await
    .unwrap();
    let thread =
        crate::thread_selection::resolve_thread_for_session(&*storage, reply.session_id, None)
            .await
            .unwrap();
    let turns = storage.list_turns_by_thread(thread.id).await.unwrap();
    assert!(
        turns[0]
            .failure_message
            .as_deref()
            .unwrap()
            .contains("message_inbound: not this one")
    );
    assert!(
        reply.response.ends_with("not this one"),
        "{}",
        reply.response
    );
    assert!(
        !reply.response.contains("message_inbound"),
        "{}",
        reply.response
    );
}

/// A message a plugin refuses is never recorded, so the conversation keeps
/// an account of the refusal in its place, carrying the turn's failure and
/// why — what a reload shows is what the open view was told.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_message_leaves_its_refusal_in_the_conversation() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, session) = state_with_refusing_plugin(root.path()).await;

    state
        .runtime_config
        .write()
        .unwrap()
        .set_default_model_id("vetoed-model".into());

    let (tx, _rx) = mpsc::unbounded_channel();
    let refusal = process_turn(
        &state,
        session.id,
        None,
        TurnInput::from("the refused text"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect_err("the plugin refuses the message");

    let detail = crate::service::ConversationService::new(
        storage.clone() as Arc<dyn swage_storage::store::Storage>,
        storage.clone() as Arc<dyn TopicStore>,
    )
    .get_conversation(session.id)
    .await
    .unwrap();
    let [account] = detail.messages.as_slice() else {
        panic!("one account and no refused text: {:?}", detail.messages);
    };
    assert_eq!(account.origin, swage_storage::MessageOrigin::Platform);
    assert_eq!(
        account.turn_state,
        Some(swage_protocol::client::conversation::TurnState::Failed)
    );
    assert_eq!(
        account.failure_message.as_deref(),
        Some(refusal.to_string().as_str()),
        "a reload shows the error the open view was sent"
    );
    assert!(
        refusal
            .to_string()
            .contains("message_inbound: not this one")
    );
    assert!(
        detail.selected_model_id.is_none(),
        "the vetoed turn cannot pin its model"
    );
    assert!(state.occupied_sessions().await.is_empty());
}

/// The client ids of the messages the views were told to give back.
fn given_back(events: &[ServerEvent]) -> Vec<Uuid> {
    events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::MessageRefused { client_id, .. } => *client_id,
            _ => None,
        })
        .collect()
}

/// A message a plugin refuses as it is sent to an idle conversation is given
/// back to the view that sent it, as a queued one is, and the views are shown
/// the account the conversation keeps in its place, with the plugin's reason
/// apart from the diagnostic.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_direct_message_is_given_back_and_its_account_shown() {
    let root = tempfile::tempdir().unwrap();
    let (state, _, session) = state_with_refusing_plugin(root.path()).await;
    let (listener, mut events) = mpsc::unbounded_channel();
    state.listen_to_session(session.id, listener).await;
    let client_id = Uuid::new_v4();

    process_person_turn(
        &state,
        session.id,
        None,
        TurnInput::text("the refused text").with_client_id(Some(client_id)),
    )
    .await
    .expect_err("the plugin refuses the message");

    let events: Vec<ServerEvent> = std::iter::from_fn(|| events.try_recv().ok()).collect();
    assert_eq!(
        given_back(&events),
        [client_id],
        "the view that sent it gives it back: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ServerEvent::RequestRecorded { .. })),
        "nothing of the refused message is shown as recorded"
    );
    let accounts: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::MessageAppended { message, .. } => Some(message),
            _ => None,
        })
        .collect();
    let [account] = accounts.as_slice() else {
        panic!("one account of the refusal is shown: {events:?}");
    };
    assert_eq!(account.origin, swage_storage::MessageOrigin::Platform);
    assert_eq!(account.refused_because.as_deref(), Some("not this one"));
}

/// A queued message a plugin refuses was already shown to the open views
/// as sent; it is not kept, so they are told to drop it, the view that sent
/// it is told to give it back, and the conversation reads as a refused direct
/// message's does.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_queued_message_is_dropped_from_the_views_showing_it() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, session) = state_with_refusing_plugin(root.path()).await;
    let thread =
        crate::thread_selection::resolve_thread_for_session(storage.as_ref(), session.id, None)
            .await
            .unwrap();
    let (listener, mut events) = mpsc::unbounded_channel();
    state.listen_to_session(session.id, listener).await;
    state
        .occupy_session(session.id, CancellationToken::new())
        .await;
    let client_id = Uuid::new_v4();
    crate::turn_queue::queue_input(
        &state,
        session.id,
        thread.id,
        TurnInput::text("the refused text").with_client_id(Some(client_id)),
        None,
    )
    .await
    .expect("queued");
    state.vacate_session(session.id).await;
    crate::turn_queue::drain_queue(&state, session.id)
        .await
        .expect_err("the plugin refuses the queued message");

    let events: Vec<ServerEvent> = std::iter::from_fn(|| events.try_recv().ok()).collect();
    let shown: Vec<Uuid> = events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::QueuedMessageSent { message, .. } => Some(message.id),
            _ => None,
        })
        .collect();
    let removed: Vec<Uuid> = events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::MessagesRemoved { message_ids, .. } => Some(message_ids.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(shown.len(), 1);
    assert_eq!(removed, shown, "the views drop the row they were shown");
    assert_eq!(
        given_back(&events),
        [client_id],
        "the view that sent it gives it back"
    );
    let messages = storage.list_messages_by_thread(thread.id).await.unwrap();
    let [account] = messages.as_slice() else {
        panic!("one account and no refused text: {messages:?}");
    };
    assert_eq!(account.origin, swage_storage::MessageOrigin::Platform);
}

/// A queued message a plugin refuses goes alone: the messages queued
/// beside it run as their turn, and the refused one leaves the account a
/// refused direct message leaves, on a failed turn of its own, and is given
/// back to the view that sent it.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_queued_message_leaves_its_neighbours_to_run() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, session) = state_with_refusing_plugin(root.path()).await;
    let thread =
        crate::thread_selection::resolve_thread_for_session(storage.as_ref(), session.id, None)
            .await
            .unwrap();
    let (listener, mut events) = mpsc::unbounded_channel();
    state.listen_to_session(session.id, listener).await;
    state
        .occupy_session(session.id, CancellationToken::new())
        .await;
    let refused_client = Uuid::new_v4();
    for (text, client_id) in [
        ("keep this", Uuid::new_v4()),
        ("the refused text", refused_client),
        ("and this", Uuid::new_v4()),
    ] {
        crate::turn_queue::queue_input(
            &state,
            session.id,
            thread.id,
            TurnInput::text(text).with_client_id(Some(client_id)),
            None,
        )
        .await
        .expect("queued");
    }
    state.vacate_session(session.id).await;
    let ran = crate::turn_queue::drain_queue(&state, session.id)
        .await
        .expect("the neighbours run")
        .expect("a turn ran");

    let events: Vec<ServerEvent> = std::iter::from_fn(|| events.try_recv().ok()).collect();
    let shown: Vec<(Uuid, String)> = events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::QueuedMessageSent { message, .. } => {
                Some((message.id, message.content.clone()))
            }
            _ => None,
        })
        .collect();
    let refused_id = shown
        .iter()
        .find(|(_, content)| content == "the refused text")
        .map(|(id, _)| *id)
        .expect("the refused row was shown as sent");
    let removed: Vec<Uuid> = events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::MessagesRemoved { message_ids, .. } => Some(message_ids.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(removed, [refused_id], "only the refused row is dropped");
    assert_eq!(
        given_back(&events),
        [refused_client],
        "only the refused message is given back"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ServerEvent::Error { .. })),
        "the turn the neighbours ran did not fail"
    );

    let messages = storage.list_messages_by_thread(thread.id).await.unwrap();
    let users: Vec<(&str, Option<Uuid>, swage_storage::MessageHistory)> = messages
        .iter()
        .filter(|message| message.origin == swage_storage::MessageOrigin::User)
        .map(|message| (message.content.as_str(), message.turn_id, message.history))
        .collect();
    assert_eq!(
        users,
        [
            (
                "keep this",
                Some(ran),
                swage_storage::MessageHistory::Replay
            ),
            ("and this", Some(ran), swage_storage::MessageHistory::Replay),
        ]
    );
    let ran_turn = storage.get_turn(ran).await.unwrap().unwrap();
    assert_eq!(ran_turn.state, TurnState::Completed);
    assert_eq!(
        ran_turn.user_input.as_deref(),
        Some("keep this\n\nand this")
    );
    let account = messages
        .iter()
        .find(|message| message.origin == swage_storage::MessageOrigin::Platform)
        .expect("the refusal's account");
    let refused_turn = storage
        .get_turn(account.turn_id.expect("the account names its turn"))
        .await
        .unwrap()
        .unwrap();
    assert_ne!(refused_turn.id, ran);
    assert_eq!(refused_turn.state, TurnState::Failed);
    assert!(
        refused_turn
            .failure_message
            .as_deref()
            .is_some_and(|message| message.contains("message_inbound: not this one")),
        "{refused_turn:?}"
    );
    assert!(state.occupied_sessions().await.is_empty());
}

/// A schedule brief refused in a queued batch ends its run on the refusal,
/// while a second queued schedule brief runs on its own turn afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_queued_brief_settles_its_run_on_the_refusal() {
    use swage_storage::{
        NewSchedule, NewScheduleRun, ScheduleCreator, ScheduleKind, ScheduleRunState,
        ScheduleRunTrigger, ScheduleStatus, ScheduleStore, SessionPolicy,
    };
    let root = tempfile::tempdir().unwrap();
    let (state, storage, session) = state_with_refusing_plugin(root.path()).await;
    let thread =
        crate::thread_selection::resolve_thread_for_session(storage.as_ref(), session.id, None)
            .await
            .unwrap();
    // One schedule per run: a schedule holds one pending run at a time.
    let mut runs = Vec::new();
    for _ in 0..2 {
        let schedule = storage
            .create_schedule(NewSchedule {
                id: Uuid::new_v4(),
                message: "brief".into(),
                status: ScheduleStatus::Active,
                kind: ScheduleKind::Interval,
                expression: "every 5 minutes".into(),
                terms: Default::default(),
                session_policy: SessionPolicy::Continuation {
                    session_id: session.id,
                },
                creator: ScheduleCreator::User,
                delivery_routing: serde_json::json!({}),
                gate: None,
                script: None,
                next_run_at: None,
                last_run_at: None,
                limits_handed_on: None,
            })
            .await
            .unwrap();
        let run = storage
            .create_schedule_run(NewScheduleRun::pending(
                schedule.id,
                ScheduleRunTrigger::Tick,
                None,
            ))
            .await
            .unwrap();
        storage
            .update_schedule_run(
                run.id,
                swage_storage::ScheduleRunUpdate {
                    session_id: Some(session.id),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        runs.push(run);
    }
    state
        .occupy_session(session.id, CancellationToken::new())
        .await;
    crate::turn_queue::queue_input(
        &state,
        session.id,
        thread.id,
        TurnInput::text("keep this"),
        None,
    )
    .await
    .expect("queued");
    for (text, run) in [("the refused brief", &runs[0]), ("a kept brief", &runs[1])] {
        crate::turn_queue::queue_input_with_attribution(
            &state,
            session.id,
            thread.id,
            TurnInput::text(text).with_origin(swage_storage::MessageOrigin::Schedule),
            None,
            None,
            Some(run.id),
            Vec::new(),
            crate::turn_queue::QueueAttendance::UnattendedUnlessBatched,
            Vec::new(),
            None,
            crate::turn::Limits::NONE,
        )
        .await
        .expect("queued");
    }
    state.vacate_session(session.id).await;
    let ran = crate::turn_queue::drain_queue(&state, session.id)
        .await
        .expect("the admitted messages run")
        .expect("a turn ran");

    let refused_run = storage.get_schedule_run(runs[0].id).await.unwrap().unwrap();
    let kept_run = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let run = storage.get_schedule_run(runs[1].id).await.unwrap().unwrap();
            if !matches!(
                run.state,
                ScheduleRunState::Pending | ScheduleRunState::Running
            ) {
                return run;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the second queued schedule run should settle on its own turn");
    assert_eq!(
        refused_run.state,
        ScheduleRunState::Failed,
        "{refused_run:?}"
    );
    assert!(
        refused_run
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("message_inbound: not this one")),
        "{refused_run:?}"
    );
    let refused_turn = refused_run.turn_id.expect("the refused run names its turn");
    assert_ne!(
        refused_turn, ran,
        "the refused brief's run is not the batch's"
    );
    assert_eq!(
        storage.get_turn(refused_turn).await.unwrap().unwrap().state,
        TurnState::Failed
    );
    // The second queued schedule runs on its own turn after the first batch,
    // taking that turn's reply as its output; this schedule has nowhere to
    // deliver it, which is not under test here.
    let kept_turn = kept_run.turn_id.expect("the kept brief names its own turn");
    assert_ne!(
        kept_turn, ran,
        "two queued schedule runs do not share a turn"
    );
    assert_ne!(kept_turn, refused_turn);
    assert_eq!(
        kept_run.output_text.as_deref(),
        Some("answer"),
        "{kept_run:?}"
    );
    assert_eq!(refused_run.output_text, None, "{refused_run:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn shared_inbound_hook_draws_once_and_keeps_its_ordered_position() {
    use swage_protocol::client::turn_graph::{
        HookAttachment, HookMode, HookPoint, RevisionActivation, StepFiller, TurnGraph, TurnSlot,
    };
    const LOCATION: &str = "hooks.message_inbound.normalise";
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    config.experimentation.locations.insert(
        LOCATION.into(),
        swage_config::model::ExperimentLocationConfig {
            enabled: true,
            forced_variant: Some("normalise-b".into()),
        },
    );
    let state = AppState::new_with_config_root(
        storage.clone() as Arc<dyn swage_storage::store::Storage>,
        storage.clone() as Arc<dyn TopicStore>,
        Arc::new(MultiRoundMockProvider::new(vec![
            provider_witness_chunks();
            5
        ])),
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    let install = |name, location: Option<&str>, mode, script| {
        let package = root.path().join(name);
        std::fs::create_dir_all(&package).unwrap();
        let variant = location.map_or_else(String::new, |location| {
            format!("variant_of = [{location:?}]")
        });
        std::fs::write(
            package.join("plugin.toml"),
            format!(
                r#"
            name = "{name}"
            version = "1"
            description = "Hook fixture."
            script = "plugin.js"
            {variant}
            [[provides.hooks]]
            point = "message_inbound"
            mode = "{mode}"
        "#
            ),
        )
        .unwrap();
        std::fs::write(package.join("plugin.js"), script).unwrap();
        let state = &state;
        async move { state.plugins.install(&package, &[], None).await }
    };
    let append = |marker| {
        format!(
            r#"swage.provide.hook("message_inbound", (event) => ({{action: "rewrite", event: {{content: event.content + " {marker}"}}}}));"#,
        )
    };
    let a = append("[A]");
    let tail = append("[after]");
    for (name, location, mode, script) in [
        ("normalise-a", Some(LOCATION), "rewrite", a.as_str()),
        (
            "normalise-b",
            Some(LOCATION),
            "veto",
            r#"
            swage.provide.hook("message_inbound", (event) => event.content === "cap"
                ? {action: "veto", reason: "Veto forbidden by attachment"}
                : {action: "rewrite", event: {content: event.content + " [B]"}});
        "#,
        ),
        ("tail", None, "rewrite", tail.as_str()),
    ] {
        install(name, location, mode, script).await.unwrap();
        state
            .plugins
            .set_enablement(name, None, true, None)
            .await
            .unwrap();
    }
    assert!(
        install("bad-location", Some("hooks.message_inbound"), "rewrite", &a)
            .await
            .is_err()
    );
    assert!(
        install(
            "wrong-point",
            Some("hooks.tool_call.normalise"),
            "rewrite",
            &a
        )
        .await
        .is_err()
    );

    let mut graph = TurnGraph::shipped();
    graph.steps.retain(|step| step.slot != TurnSlot::Succession);
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    graph.hooks = vec![
        HookAttachment {
            function: Some("normalise".into()),
            point: HookPoint::MessageInbound,
            plugin: "normalise-a".into(),
            mode: HookMode::Rewrite,
            placed_by: None,
        },
        HookAttachment {
            function: None,
            point: HookPoint::MessageInbound,
            plugin: "tail".into(),
            mode: HookMode::Rewrite,
            placed_by: None,
        },
    ];
    let revision = state.turn_graph.propose(graph.clone(), None).await.unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{revision:?}"
    );

    let mut duplicate = graph.clone();
    duplicate.hooks.push(HookAttachment {
        plugin: "normalise-b".into(),
        ..graph.hooks[0].clone()
    });
    let mut unrelated_default = graph.clone();
    unrelated_default.hooks[0].plugin = "tail".into();
    let mut bypass = graph.clone();
    bypass.hooks[0].function = None;
    let mut too_strong = graph.clone();
    too_strong.hooks[0].mode = HookMode::Veto;
    for invalid in [duplicate, unrelated_default, bypass, too_strong] {
        let refused = state.turn_graph.propose(invalid, None).await.unwrap();
        assert_ne!(
            refused.activation,
            RevisionActivation::Active,
            "{refused:?}"
        );
    }

    let new_session = || async {
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: session.agent_id,
            },
        )
        .await
        .unwrap();
        session.id
    };
    let state_ref = &state;
    let run = |session_id, content: &'static str| async move {
        let (tx, _rx) = mpsc::unbounded_channel();
        process_turn(
            state_ref,
            session_id,
            None,
            TurnInput::from(content),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .unwrap();
    };
    let session = new_session().await;
    run(session, "forced").await;
    run(session, "cap").await;
    state
        .plugins
        .set_enablement("normalise-b", Some(topic.id), false, None)
        .await
        .unwrap();
    run(session, "disabled in topic").await;
    state
        .plugins
        .set_enablement("normalise-b", Some(topic.id), true, None)
        .await
        .unwrap();

    state
        .runtime_config
        .write()
        .unwrap()
        .experimentation
        .locations
        .get_mut(LOCATION)
        .unwrap()
        .enabled = false;
    run(session, "same session").await;
    let fresh = new_session().await;
    run(fresh, "fresh").await;

    let conversations = crate::service::ConversationService::new(storage.clone(), storage.clone());
    for (session, expected, owner, reason) in [
        (
            session,
            vec![
                "forced [B] [after]",
                "cap [after]",
                "disabled in topic [after]",
                "same session [B] [after]",
            ],
            "normalise-b",
            "forced",
        ),
        (fresh, vec!["fresh [A] [after]"], "normalise-a", "disabled"),
    ] {
        let messages = conversations
            .get_conversation(session)
            .await
            .unwrap()
            .messages;
        let stored: Vec<_> = messages
            .iter()
            .filter(|message| message.role == "user")
            .map(|message| message.content.as_str())
            .collect();
        assert_eq!(stored, expected);
        let audit = storage.list_audit_events_by_session(session).await.unwrap();
        let events: Vec<_> = audit
            .iter()
            .filter(|event| event.entity_id == LOCATION)
            .collect();
        let draws: Vec<_> = events
            .iter()
            .filter(|event| event.event_kind == "variant_selected")
            .collect();
        assert_eq!(draws.len(), 1);
        assert_eq!(draws[0].metadata["variant"], owner);
        assert_eq!(draws[0].metadata["reason"], reason);
        let admitted: Vec<_> = events
            .iter()
            .filter(|event| event.event_kind == "plugin_hook_admitted")
            .collect();
        assert_eq!(admitted.len(), if session == fresh { 1 } else { 3 });
        assert!(
            admitted
                .iter()
                .all(|event| event.metadata["plugin"] == owner
                    && event.metadata["revision"] == 1
                    && event.metadata["graph_revision"] == revision.revision)
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_kind == "plugin_hook_skipped")
                .count(),
            usize::from(session != fresh)
        );
    }
}

struct PausingInboundRefusal {
    reached: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Hook for PausingInboundRefusal {
    fn name(&self) -> &str {
        "pause-inbound-refusal"
    }

    async fn execute(&self, event: &HookEvent) -> HookOutcome {
        if matches!(event, HookEvent::BeforeInbound { .. }) {
            self.reached.notify_one();
            self.release.notified().await;
            return HookOutcome::Block("blocked by test hook".into());
        }
        HookOutcome::Continue
    }
}

#[tokio::test]
async fn stop_during_inbound_refusal_leaves_the_unadmitted_request_out_of_history() {
    let (mut state, session_id) = make_state_with_session(vec![]).await;
    let reached = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut hooks = HookRegistry::new();
    hooks.register(HookRegistration::new(Arc::new(PausingInboundRefusal {
        reached: Arc::clone(&reached),
        release: Arc::clone(&release),
    })));
    state.hook_registry = Some(Arc::new(hooks));
    let state = Arc::new(state);
    let (listener, mut events) = mpsc::unbounded_channel();
    state.listen_to_session(session_id, listener).await;
    let client_id = Uuid::new_v4();
    let task = tokio::spawn({
        let state = Arc::clone(&state);
        async move {
            process_person_turn(
                &state,
                session_id,
                None,
                TurnInput::text("cancel this request").with_client_id(Some(client_id)),
            )
            .await
        }
    });

    tokio::time::timeout(std::time::Duration::from_secs(5), reached.notified())
        .await
        .expect("the inbound hook is waiting");
    cancel_turn(&state, session_id).await.unwrap();
    release.notify_one();
    task.await.unwrap().unwrap_err();

    let conversation = crate::service::ConversationService::new(
        Arc::clone(&state.storage),
        Arc::clone(&state.topic_store),
    )
    .get_conversation(session_id)
    .await
    .unwrap();
    assert!(conversation.messages.is_empty());
    let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
    let turn_id = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::Cancelled { turn_id } => Some(*turn_id),
            _ => None,
        })
        .expect("the view hears that the turn stopped");
    let stored = state.storage.get_turn(turn_id).await.unwrap().unwrap();
    assert_eq!(stored.state, swage_storage::TurnState::Cancelled);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ServerEvent::RequestRecorded { .. }))
    );
}

struct PausingInboundAllow {
    reached: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Hook for PausingInboundAllow {
    fn name(&self) -> &str {
        "pause-inbound-allow"
    }

    async fn execute(&self, event: &HookEvent) -> HookOutcome {
        if matches!(event, HookEvent::BeforeInbound { .. }) {
            self.reached.notify_one();
            self.release.notified().await;
        }
        HookOutcome::Continue
    }
}

#[tokio::test]
async fn shutdown_during_inbound_hook_emits_no_request_recorded_while_admitted_request_does() {
    let (mut state, session_id) = make_state_with_session(vec![]).await;
    let reached = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut hooks = HookRegistry::new();
    hooks.register(HookRegistration::new(Arc::new(PausingInboundAllow {
        reached: Arc::clone(&reached),
        release: Arc::clone(&release),
    })));
    state.hook_registry = Some(Arc::new(hooks));
    let state = Arc::new(state);
    let (listener, mut events) = mpsc::unbounded_channel();
    state.listen_to_session(session_id, listener).await;
    let client_id = Uuid::new_v4();
    let task = tokio::spawn({
        let state = Arc::clone(&state);
        async move {
            process_person_turn(
                &state,
                session_id,
                None,
                TurnInput::text("sent with picture before shutdown")
                    .with_client_id(Some(client_id)),
            )
            .await
        }
    });

    tokio::time::timeout(std::time::Duration::from_secs(5), reached.notified())
        .await
        .expect("the inbound hook is waiting");
    crate::shutdown::shutdown_active_turns(&state).await;
    release.notify_one();
    let _ = task.await.unwrap();

    let conversation = crate::service::ConversationService::new(
        Arc::clone(&state.storage),
        Arc::clone(&state.topic_store),
    )
    .get_conversation(session_id)
    .await
    .unwrap();
    assert!(
        conversation.messages.is_empty(),
        "an un-admitted turn interrupted by shutdown leaves no message row"
    );
    let captured: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
    assert!(
        captured.iter().any(|event| matches!(
            event,
            ServerEvent::TurnStarted { client_id: Some(id), .. } if *id == client_id
        )),
        "TurnStarted arrived before admission finished"
    );
    assert!(
        !captured
            .iter()
            .any(|event| matches!(event, ServerEvent::RequestRecorded { .. })),
        "RequestRecorded must not be emitted before storage records the request"
    );
}

#[tokio::test]
async fn admitted_person_request_emits_request_recorded_before_reply_completes() {
    let (state, session_id) = make_state_with_session(vec![
        swage_core::StreamChunk::Delta {
            content: "reply".into(),
        },
        swage_core::StreamChunk::Done {
            finish_reason: None,
        },
    ])
    .await;
    let state = Arc::new(state);
    let (listener, mut events) = mpsc::unbounded_channel();
    state.listen_to_session(session_id, listener).await;
    let client_id = Uuid::new_v4();
    process_person_turn(
        &state,
        session_id,
        None,
        TurnInput::text("admitted direct send").with_client_id(Some(client_id)),
    )
    .await
    .unwrap();

    let captured: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
    let recorded_pos = captured
        .iter()
        .position(|event| {
            matches!(
                event,
                ServerEvent::RequestRecorded { message, .. } if message.client_id == Some(client_id)
            )
        })
        .expect("RequestRecorded is emitted for an admitted person request");
    let token_pos = captured
        .iter()
        .position(|event| matches!(event, ServerEvent::Token { .. }))
        .expect("Token is emitted for the reply");
    assert!(
        recorded_pos < token_pos,
        "RequestRecorded must precede reply streaming"
    );
}
