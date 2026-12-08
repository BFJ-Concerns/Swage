//! A reply control whose handler asks for a fresh reply: the request is sent
//! again on a branch, and the control's request reaches the plugin's own
//! steps in that turn and no other plugin's.

use serde_json::json;
use swage_protocol::client::plugin::InvokeReplyControlRequest;
use swage_protocol::client::turn_graph::{
    RevisionActivation, StepFiller, StepPosition, TurnGraph, TurnSlot, TurnStep,
};
use swage_storage::fixtures::new_session;
use swage_storage::model::NewThread;
use swage_storage::store::{
    AuditStore, MessageStore, SessionStore, Storage, TopicStore, TurnStore,
};
use tokio::sync::{Mutex, mpsc};

use super::*;
use crate::subscription::SubscriptionState;
use crate::test_support::{CapturingMultiRoundProvider, provider_witness_chunks};
use crate::turn::{TurnInput, process_turn};

/// A package with a reply control that asks for a fresh reply and a step
/// that tells the model what its context held of the control's request.
fn write_package(root: &std::path::Path, name: &str, provides: &str, script: &str) {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("plugin.toml"),
        format!(
            "name = \"{name}\"\nversion = \"1\"\ndescription = \"Redoes replies.\"\nscript = \"plugin.js\"\n{provides}"
        ),
    )
    .unwrap();
    std::fs::write(dir.join("plugin.js"), script).unwrap();
}

/// A step that appends what its context holds of a control's request.
fn tell_step(slot: &str) -> String {
    format!(
        r#"swage.provide.slot("{slot}", ({{ messages }}, context) => ({{
            messages: [...messages, {{ role: "user", content: JSON.stringify(context.replyRequest ?? null) }}]
        }}));"#
    )
}

struct Conversation {
    state: AppState,
    storage: Arc<swage_storage::SqliteStorage>,
    session_id: Uuid,
    thread_id: Uuid,
    requests: Arc<std::sync::Mutex<Vec<swage_core::CompletionRequest>>>,
    _root: tempfile::TempDir,
}

/// A conversation that has had one turn, with the `redo` plugin's step and
/// the `other` plugin's step before each model call.
async fn conversation() -> Conversation {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let (provider, requests) = CapturingMultiRoundProvider::new(vec![
        provider_witness_chunks(),
        provider_witness_chunks(),
    ]);
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    let state = AppState::new_with_config_root(
        storage.clone() as Arc<dyn Storage>,
        storage.clone() as Arc<dyn TopicStore>,
        Arc::new(provider) as Arc<dyn swage_provider::LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    write_package(
        root.path(),
        "redo",
        "[[provides.reply_controls]]\nname = \"redo\"\nlabel = \"Redo\"\ntext_label = \"How\"\n\
         [[provides.reply_controls]]\nname = \"note\"\nlabel = \"Note\"\n\
         [[provides.slots]]\nname = \"redo_tell\"\n",
        &format!(
            r#"swage.provide.replyControl("redo", () => ({{
                message: "Asking again.",
                fresh_reply: {{ data: {{ tone: "brief" }} }},
            }}));
            swage.provide.replyControl("note", () => ({{ message: "Noted." }}));
            {}"#,
            tell_step("redo_tell")
        ),
    );
    write_package(
        root.path(),
        "other",
        "[[provides.slots]]\nname = \"other_tell\"\n",
        &tell_step("other_tell"),
    );
    for name in ["redo", "other"] {
        state
            .plugins
            .install(&root.path().join(name), &[], None)
            .await
            .unwrap();
        state
            .plugins
            .set_enablement(name, None, true, None)
            .await
            .unwrap();
    }
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    let body = graph
        .steps
        .iter()
        .position(|step| step.slot == TurnSlot::ModelCall)
        .unwrap();
    for name in ["other", "redo"] {
        graph.steps.insert(
            body,
            TurnStep {
                id: format!("{name}_tell"),
                slot: TurnSlot::ModelCall,
                position: StepPosition::Before,
                filler: StepFiller::Plugin { name: name.into() },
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
        TurnInput::from("Say hello."),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();
    Conversation {
        state,
        storage,
        session_id: session.id,
        thread_id: thread.id,
        requests,
        _root: root,
    }
}

/// The last two messages a model request carried: what the `redo` step and
/// then the `other` step were handed of the control's request.
fn told(request: &swage_core::CompletionRequest) -> (Value, Value) {
    let texts: Vec<Value> = request.messages[request.messages.len() - 2..]
        .iter()
        .map(|message| serde_json::from_str(&message.text_content()).unwrap())
        .collect();
    (texts[0].clone(), texts[1].clone())
}

async fn invoke_on(
    conversation: &Conversation,
    message_id: Uuid,
    control: &str,
    text: Option<&str>,
) -> Result<ReplyControlOutcome, ReplyControlError> {
    invoke(
        &conversation.state,
        ReplyControlCall {
            session_id: conversation.session_id,
            message_id,
            plugin: "redo",
            control,
            request: InvokeReplyControlRequest {
                revision: 1,
                text: text.map(str::to_owned),
            },
        },
    )
    .await
}

async fn invocations(conversation: &Conversation) -> Vec<Value> {
    conversation
        .storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.event_kind == "plugin_reply_control_invoked")
        .map(|event| event.metadata)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_control_starts_a_fresh_reply_on_a_branch_and_hands_its_request_to_its_own_steps() {
    let conversation = conversation().await;
    let storage = &conversation.storage;
    let first = conversation.requests.lock().unwrap()[0].clone();
    assert_eq!(told(&first), (Value::Null, Value::Null));
    let messages = storage
        .list_messages_by_thread(conversation.thread_id)
        .await
        .unwrap();
    let request = messages.iter().find(|m| m.role == Role::User).unwrap();
    let reply = messages
        .iter()
        .rfind(|m| m.role == Role::Assistant)
        .unwrap();

    let outcome = invoke_on(&conversation, reply.id, "redo", Some("shorter"))
        .await
        .expect("the control ran and started a reply");
    assert_eq!(outcome.message, "Asking again.");
    let started = outcome.started_reply.expect("a fresh reply");
    assert_eq!(started.branch.parent_thread_id, conversation.thread_id);
    assert_eq!(started.branch.branched_from_message_id, request.id);

    let turn = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let turn = storage.get_turn(started.turn_id).await.unwrap().unwrap();
            if turn.state.is_terminal() {
                break turn;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the fresh reply finishes");
    assert_eq!(turn.thread_id, started.branch.child_thread_id);
    assert_eq!(turn.assistant_response.as_deref(), Some("answer"));
    assert!(
        turn.attribution.attended,
        "the fresh reply is recorded as the person's own turn"
    );

    // The branch holds the request sent again and its new reply, and not
    // the reply the control was used on.
    let branch: Vec<_> = storage
        .list_messages_by_thread(started.branch.child_thread_id)
        .await
        .unwrap()
        .into_iter()
        .map(|message| (message.role, message.content))
        .collect();
    assert_eq!(
        branch,
        vec![
            (Role::User, "Say hello.".to_owned()),
            (Role::Assistant, "answer".to_owned()),
        ]
    );

    let second = conversation.requests.lock().unwrap()[1].clone();
    assert_eq!(
        told(&second),
        (
            json!({
                "plugin": "redo",
                "control": "redo",
                "reply": reply.id,
                "text": "shorter",
                "data": { "tone": "brief" },
            }),
            Value::Null,
        ),
        "the plugin's own step is handed the request; another plugin's is not"
    );

    let recorded = invocations(&conversation).await;
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0]["fresh_reply"],
        json!({
            "data": { "tone": "brief" },
            "thread_id": started.branch.child_thread_id,
            "turn_id": started.turn_id,
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_control_that_asks_for_nothing_starts_no_reply() {
    let conversation = conversation().await;
    let reply = conversation
        .storage
        .list_messages_by_thread(conversation.thread_id)
        .await
        .unwrap()
        .into_iter()
        .rfind(|m| m.role == Role::Assistant)
        .unwrap();
    let outcome = invoke_on(&conversation, reply.id, "note", None)
        .await
        .unwrap();
    assert_eq!(outcome.message, "Noted.");
    assert!(outcome.started_reply.is_none());
    assert!(
        conversation
            .storage
            .list_branches_by_session(conversation.session_id)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(invocations(&conversation).await[0]["fresh_reply"].is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fresh_reply_is_not_started_while_the_conversation_is_answering() {
    let conversation = conversation().await;
    let reply = conversation
        .storage
        .list_messages_by_thread(conversation.thread_id)
        .await
        .unwrap()
        .into_iter()
        .rfind(|m| m.role == Role::Assistant)
        .unwrap();
    let _running = conversation
        .state
        .turn_ownership
        .session(conversation.session_id)
        .claim()
        .await
        .unwrap()
        .start(Uuid::new_v4(), tokio_util::sync::CancellationToken::new());

    let error = invoke_on(&conversation, reply.id, "redo", None)
        .await
        .expect_err("the reply cannot start");
    let ReplyControlError::Failed(message) = error else {
        panic!("{error:?}");
    };
    assert!(message.starts_with("Asking again."), "{message}");
    assert!(message.contains("still answering"), "{message}");
    assert!(
        conversation
            .storage
            .list_branches_by_session(conversation.session_id)
            .await
            .unwrap()
            .is_empty(),
        "no branch is left behind"
    );
    let recorded = invocations(&conversation).await;
    assert_eq!(recorded[0]["outcome"], "fresh_reply_not_started");
    assert!(
        recorded[0]["fresh_reply"]["not_started"]
            .as_str()
            .is_some_and(|reason| reason.contains("still answering")),
        "{}",
        recorded[0]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_that_answers_no_persons_request_has_nothing_to_ask_again() {
    let conversation = conversation().await;
    let reply = conversation
        .storage
        .create_message(swage_storage::model::NewMessage {
            thread_id: conversation.thread_id,
            turn_id: None,
            role: Role::Assistant,
            origin: swage_protocol::client::conversation::MessageOrigin::Assistant,
            delivered: false,
            content: "A notice.".into(),
            attachments: Vec::new(),
            position: 10,
            agent_id: swage_storage::fixtures::FIXTURE_AGENT_ID.into(),
        })
        .await
        .unwrap();
    let error = invoke_on(&conversation, reply.id, "redo", None)
        .await
        .expect_err("nothing to ask again");
    assert!(
        error.to_string().contains("nothing to ask again"),
        "{error}"
    );
}
