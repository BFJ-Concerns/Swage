//! A reply control whose handler asks for a fresh reply: the request is sent
//! again on a branch, and the control's request reaches the plugin's own
//! steps in that turn and no other plugin's.

use serde_json::json;
use swage_protocol::client::plugin::InvokeReplyControlRequest;
use swage_protocol::client::turn_graph::{
    HookAttachment, HookMode, HookPoint, RevisionActivation, StepFiller, StepPosition, TurnGraph,
    TurnSlot, TurnStep,
};
use swage_storage::fixtures::new_session;
use swage_storage::model::NewThread;
use swage_storage::store::{
    AuditStore, ContextSnapshotStore, MessageStore, SessionStore, Storage, ToolCallStore,
    TopicStore, TurnStore,
};
use tokio::sync::{Mutex, mpsc};

use super::*;
use crate::service::ConversationService;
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
            messages: [...messages.filter(message => message.role !== "assistant" || message.tool_replay || message.tool_calls), {{
                role: "user",
                content: JSON.stringify({{
                    request: context.replyRequest ?? null,
                    position: context.conversationPosition,
                }}),
            }}]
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
    conversation_with_rounds(vec![provider_witness_chunks(); 4]).await
}

async fn conversation_with_rounds(rounds: Vec<Vec<swage_core::StreamChunk>>) -> Conversation {
    conversation_serving(rounds, None).await
}

struct ReadFixture;

#[async_trait::async_trait]
impl swage_tool::tool::Tool for ReadFixture {
    fn name(&self) -> &str {
        "file_read"
    }

    fn description(&self) -> &str {
        "Read a fixture."
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"path": {"type": "string"}}})
    }

    async fn execute(
        &self,
        _: Value,
        _: &dyn swage_tool::context::ToolContext,
    ) -> Result<Value, swage_core::ToolError> {
        Ok(json!({"content": "fixture"}))
    }
}

const FAILURE: &str = "The requested preparation could not finish.";
const FAILING_STEP: &str = "fail_preparation";

async fn conversation_with_failing_step(
    failing_step: Option<(TurnSlot, StepPosition)>,
) -> Conversation {
    let answer = if matches!(failing_step, Some((TurnSlot::ToolDispatch, _))) {
        use swage_core::{FinishReason, StreamChunk};
        vec![
            StreamChunk::Delta {
                content: "Working.".into(),
            },
            StreamChunk::ToolUse {
                call_id: "first".into(),
                name: "file_read".into(),
                arguments: json!({"path": "fixture"}),
            },
            StreamChunk::ToolUse {
                call_id: "second".into(),
                name: "file_read".into(),
                arguments: json!({"path": "fixture"}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ]
    } else {
        provider_witness_chunks()
    };
    conversation_serving(vec![provider_witness_chunks(), answer], failing_step).await
}

/// The conversation's fixture: the provider answers with `rounds`, and
/// `failing_step`, where given, places the `redo` plugin's failing step
/// there.
async fn conversation_serving(
    rounds: Vec<Vec<swage_core::StreamChunk>>,
    failing_step: Option<(TurnSlot, StepPosition)>,
) -> Conversation {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let (provider, requests) = CapturingMultiRoundProvider::new(rounds);
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    let state = AppState::new_with_config_root(
        storage.clone() as Arc<dyn Storage>,
        storage.clone() as Arc<dyn TopicStore>,
        Arc::new(provider) as Arc<dyn swage_provider::LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(ReadFixture) as Arc<dyn swage_tool::tool::Tool>
        ]),
        None,
        root.path().to_owned(),
    );
    write_package(
        root.path(),
        "redo",
        "variant_of = [\"hooks.turn_end.end\"]\n\
         [[provides.reply_controls]]\nname = \"redo\"\nlabel = \"Redo\"\ntext_label = \"How\"\n\
         [[provides.reply_controls]]\nname = \"note\"\nlabel = \"Note\"\n\
         [[provides.slots]]\nname = \"redo_tell\"\n\
         [[provides.slots]]\nname = \"context_program\"\n\
         [[provides.slots]]\nname = \"fail_preparation\"\n\
         [[provides.hooks]]\npoint = \"message_inbound\"\nmode = \"rewrite\"\n\
         [[provides.hooks]]\npoint = \"turn_end\"\nmode = \"observe\"\n\
         [[provides.tools]]\nname = \"read_position\"\ndescription = \"Read the turn position.\"\nparameters = { type = \"object\" }\n",
        &format!(
            r#"swage.provide.replyControl("redo", ({{ text }}) => ({{
                message: "Asking again.",
                fresh_reply: {{
                    data: {{ tone: "brief" }},
                    ...(text === "shorter" || !text ? {{}} : {{ on_step_failure: JSON.parse(text) }}),
                }},
            }}));
            swage.provide.slot("{FAILING_STEP}", () => {{ throw new Error("{FAILURE}"); }});
            swage.provide.replyControl("note", (_, context) => ({{
                message: context.conversationPosition.priorAssistantReplies
                    ? JSON.stringify(context.conversationPosition)
                    : "Noted.",
            }}));
            swage.provide.tool("read_position", (_, context) => context.conversationPosition);
            swage.provide.slot("context_program", (input, context) => ({{
                messages: [
                    ...[...input.elements].sort((a, b) => b.priority - a.priority)
                        .flatMap(element => element.rendered_messages),
                    {{ role: "user", content: "Assembly position: " + JSON.stringify(context.conversationPosition) }},
                ],
            }}));
            swage.provide.hook("message_inbound", (event, context) => {{
                if (event.content !== "Read position") return {{ action: "continue" }};
                return {{ action: "rewrite", event: {{ content: JSON.stringify(context.conversationPosition) }} }};
            }});
            // An answer no hook may give, so the audit trail keeps what
            // the hook was handed.
            swage.provide.hook("turn_end", (event) => ({{ action: `ended ${{event.turnId}} ${{event.state}}` }}));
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
        step.filler = if step.slot == TurnSlot::ContextProgram {
            StepFiller::Plugin {
                name: "redo".into(),
            }
        } else {
            StepFiller::Builtin
        };
    }
    graph.hooks.push(HookAttachment {
        point: HookPoint::MessageInbound,
        plugin: "redo".into(),
        mode: HookMode::Rewrite,
        function: None,
        placed_by: None,
    });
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
    if let Some((slot, position)) = failing_step {
        let body = graph
            .steps
            .iter()
            .position(|step| step.slot == slot && step.position == StepPosition::Body)
            .unwrap();
        let index = if position == StepPosition::After {
            body + 1
        } else {
            body
        };
        graph.steps.insert(
            index,
            TurnStep {
                id: FAILING_STEP.into(),
                slot,
                position,
                filler: StepFiller::Plugin {
                    name: "redo".into(),
                },
                placed_by: None,
            },
        );
    }
    graph.hooks.push(HookAttachment {
        function: Some("end".into()),
        point: HookPoint::TurnEnd,
        plugin: "redo".into(),
        mode: HookMode::Observe,
        placed_by: None,
    });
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
    (texts[0]["request"].clone(), texts[1]["request"].clone())
}

fn assert_positions(request: &swage_core::CompletionRequest, replies: u32, compacted: u32) {
    let expected = json!({ "priorAssistantReplies": replies, "priorCompactedTurns": compacted });
    let assembled = request
        .messages
        .iter()
        .find_map(|message| {
            message
                .text_content()
                .strip_prefix("Assembly position: ")
                .map(str::to_owned)
        })
        .expect("the context program's witness");
    assert_eq!(serde_json::from_str::<Value>(&assembled).unwrap(), expected);
    for message in &request.messages[request.messages.len() - 2..] {
        let witness: Value = serde_json::from_str(&message.text_content()).unwrap();
        assert_eq!(witness["position"], expected);
    }
    assert!(
        request
            .messages
            .iter()
            .all(|message| message.role() != Role::Assistant || message.text_content() != "answer")
    );
}

async fn send(conversation: &Conversation, thread: Uuid, text: &str) {
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &conversation.state,
        conversation.session_id,
        Some(thread),
        TurnInput::from(text),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();
}

async fn invoke_on(
    conversation: &Conversation,
    message_id: Uuid,
    control: &str,
    text: Option<&str>,
) -> Result<ReplyControlOutcome, ReplyControlError> {
    invoke(
        &conversation.state,
        &RouteCaller::default(),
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
    assert_positions(&first, 0, 0);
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
    assert_positions(&second, 0, 0);
    let control_start = storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.event_kind == "plugin_reply_control_started")
        .unwrap();
    assert_eq!(
        control_start.metadata["conversation_position"],
        json!({ "priorAssistantReplies": 0, "priorCompactedTurns": 0 })
    );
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
async fn conversation_position_is_shared_by_the_slot_hook_step_and_tool_on_a_later_turn() {
    use swage_core::StreamChunk;
    let conversation = conversation_with_rounds(vec![
        provider_witness_chunks(),
        vec![
            StreamChunk::ToolUse {
                call_id: "read-position".into(),
                name: "read_position".into(),
                arguments: json!({}),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        provider_witness_chunks(),
    ])
    .await;
    send(&conversation, conversation.thread_id, "Read position").await;
    let expected = json!({ "priorAssistantReplies": 1, "priorCompactedTurns": 0 });
    let messages = conversation
        .storage
        .list_messages_by_thread(conversation.thread_id)
        .await
        .unwrap();
    let input = messages
        .iter()
        .rfind(|message| message.role == Role::User)
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&input.content).unwrap(),
        expected
    );
    let calls = conversation
        .storage
        .list_tool_calls_by_turn(input.turn_id.unwrap())
        .await
        .unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(calls[0].result.as_deref().unwrap()).unwrap(),
        expected
    );
    let requests = conversation.requests.lock().unwrap();
    assert_positions(&requests[1], 1, 0);
    assert_positions(&requests[2], 1, 0);
}

async fn position_after_branching(replacement: &str) {
    use swage_protocol::client::conversation::CreateConversationBranchRequest;

    let conversation = conversation().await;
    let storage = &conversation.storage;
    let root = conversation.thread_id;
    let first = storage.list_turns_by_thread(root).await.unwrap()[0].id;
    // Keep two removals in one turn's report and one no-op on the next.
    // The position counts turns whose history shrank, not passes.
    storage
        .store_snapshot(
            first,
            &json!({
                "compaction_applied": [
                    { "element": "history", "messages_removed": 2 },
                    { "element": "agent_history", "messages_removed": 1 },
                ]
            })
            .to_string(),
        )
        .await
        .unwrap();
    send(&conversation, root, "A second request.").await;
    let messages = storage.list_messages_by_thread(root).await.unwrap();
    let original = messages
        .iter()
        .find(|message| message.content == "A second request.")
        .unwrap();
    let second = original.turn_id.unwrap();
    let reply = messages
        .iter()
        .find(|message| message.turn_id == Some(second) && message.role == Role::Assistant)
        .unwrap();
    storage
        .store_snapshot(
            second,
            &json!({
                "compaction_applied": [{ "element": "history", "messages_removed": 0 }]
            })
            .to_string(),
        )
        .await
        .unwrap();
    send(&conversation, root, "A third request.").await;
    {
        let requests = conversation.requests.lock().unwrap();
        assert_positions(&requests[1], 1, 1);
        assert_positions(&requests[2], 2, 1);
    }
    // A control on an older reply sees the earlier prefix, even though the
    // source branch has gone on to another completed turn.
    let outcome = invoke_on(&conversation, reply.id, "note", None)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&outcome.message).unwrap(),
        json!({ "priorAssistantReplies": 1, "priorCompactedTurns": 1 })
    );
    let control = storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.event_kind == "plugin_reply_control_started")
        .unwrap();
    assert_eq!(
        control.metadata["conversation_position"],
        json!({
            "priorAssistantReplies": 1, "priorCompactedTurns": 1
        })
    );

    // Compaction on the source reply being replaced stays on that branch.
    storage
        .store_snapshot(
            second,
            &json!({
                "compaction_applied": [{ "element": "history", "messages_removed": 1 }]
            })
            .to_string(),
        )
        .await
        .unwrap();
    let branch = ConversationService::new(storage.clone(), storage.clone())
        .create_branch(
            conversation.session_id,
            CreateConversationBranchRequest {
                thread_id: root,
                from_message_id: original.id,
                before: Some(true),
            },
        )
        .await
        .unwrap();
    send(&conversation, branch.child_thread_id, replacement).await;
    assert_positions(&conversation.requests.lock().unwrap()[3], 1, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn conversation_position_after_edit_tracks_only_the_retained_prefix() {
    Box::pin(position_after_branching("An edited second request.")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn conversation_position_after_ask_again_excludes_the_reply_it_replaces() {
    Box::pin(position_after_branching("A second request.")).await;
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
            agent_id: swage_storage::fixtures::FIXTURE_AGENT_ID.into(),
            ..swage_storage::fixtures::new_message(
                conversation.thread_id,
                Role::Assistant,
                "A notice.",
                10,
            )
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

async fn prepare_failed_reply(
    conversation: &Conversation,
    policy: Value,
) -> Result<ReplyControlOutcome, ReplyControlError> {
    let reply = conversation
        .storage
        .list_messages_by_thread(conversation.thread_id)
        .await
        .unwrap()
        .into_iter()
        .rfind(|message| message.role == Role::Assistant)
        .unwrap();
    invoke_on(conversation, reply.id, "redo", Some(&policy.to_string())).await
}

async fn step_visits(conversation: &Conversation, turn_id: Uuid) -> Vec<Value> {
    conversation
        .storage
        .list_audit_events_by_session(conversation.session_id)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| {
            event.event_kind == "turn_graph_step"
                && event.entity_id == FAILING_STEP
                && event.metadata["turn_id"] == json!(turn_id)
        })
        .map(|event| event.metadata)
        .collect()
}

async fn settled_reply(
    conversation: &Conversation,
    started: &swage_protocol::client::plugin::StartedReply,
) -> swage_storage::Turn {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let turn = conversation
                .storage
                .get_turn(started.turn_id)
                .await
                .unwrap()
                .unwrap();
            if turn.state.is_terminal() {
                return turn;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the requested reply settles")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_failure_reports_on_the_reply_and_preserves_the_fallback() {
    let conversation =
        conversation_with_failing_step(Some((TurnSlot::ModelCall, StepPosition::Before))).await;
    let ordinary = conversation
        .storage
        .list_turns_by_thread(conversation.thread_id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(ordinary.state, swage_storage::TurnState::Completed);
    assert!(ordinary.step_failure_notices.is_empty());
    assert!(ordinary.failure_message.is_none());
    let silent = &step_visits(&conversation, ordinary.id).await[0];
    assert_eq!(silent["outcome"], "failed");
    assert_eq!(silent["reported"], false);
    assert_eq!(silent["stopped"], false);
    let reply = conversation
        .storage
        .list_messages_by_thread(conversation.thread_id)
        .await
        .unwrap()
        .into_iter()
        .rfind(|message| message.role == Role::Assistant)
        .unwrap();

    let policy = json!({ (FAILING_STEP): "report" });
    let started = prepare_failed_reply(&conversation, policy.clone())
        .await
        .unwrap()
        .started_reply
        .unwrap();
    let turn = settled_reply(&conversation, &started).await;
    assert_eq!(turn.state, swage_storage::TurnState::Completed);
    assert_eq!(turn.assistant_response.as_deref(), Some("answer"));
    assert_eq!(turn.step_failure_notices, [FAILURE]);
    let requests = conversation.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    // The failed step's fallback is the input it was handed, so the model
    // sees the conversation, what the earlier steps added and the tools, the
    // same as without a policy; only the control's own two messages differ.
    let (ordinary_sent, reply_sent) = (&requests[0], &requests[1]);
    assert_eq!(reply_sent.messages.len(), ordinary_sent.messages.len());
    let kept = reply_sent.messages.len() - 2;
    // Each request builds its messages afresh, so their ids and times
    // differ, and each turn's opening carries the time it began.
    let sent = |request: &swage_core::CompletionRequest| {
        request.messages[..kept]
            .iter()
            .map(|message| {
                let parts = message
                    .content()
                    .iter()
                    .filter(|part| swage_context::turn_time::turn_time_in(part).is_none())
                    .cloned()
                    .collect();
                let message = swage_core::ChatMessage::new_parts(message.role(), parts);
                let mut message = serde_json::to_value(message).unwrap();
                let fields = message.as_object_mut().unwrap();
                fields.remove("id");
                fields.remove("created_at");
                message
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(sent(reply_sent), sent(ordinary_sent));
    assert_eq!(reply_sent.tool_definitions, ordinary_sent.tool_definitions);
    assert!(
        reply_sent.messages[kept..]
            .iter()
            .all(|message| message.role() == Role::User)
    );
    assert_eq!(
        told(&requests[1]),
        (
            json!({
                "plugin": "redo",
                "control": "redo",
                "reply": reply.id,
                "text": policy.to_string(),
                "data": { "tone": "brief" },
            }),
            Value::Null,
        )
    );
    let detail = crate::service::ConversationService::new(
        conversation.storage.clone(),
        conversation.storage.clone(),
    )
    .get_thread_detail(turn.thread_id)
    .await
    .unwrap();
    assert!(detail.messages[0].step_failure_notices.is_empty());
    assert_eq!(detail.messages[1].step_failure_notices, [FAILURE]);
    let visit = &step_visits(&conversation, turn.id).await[0];
    assert_eq!(visit["failure_action"], "report");
    assert_eq!(visit["reported"], true);
    assert_eq!(visit["stopped"], false);
    assert_eq!(visit["notice"], FAILURE);
    assert!(visit["failure"].as_str().unwrap().contains(FAILING_STEP));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_failure_stops_at_context_and_model_boundaries() {
    for (slot, position, requests) in [
        (TurnSlot::ContextProgram, StepPosition::Before, 1),
        (TurnSlot::ContextProgram, StepPosition::After, 1),
        (TurnSlot::ModelCall, StepPosition::Before, 1),
        (TurnSlot::ModelCall, StepPosition::After, 2),
    ] {
        let conversation = conversation_with_failing_step(Some((slot, position))).await;
        let started = prepare_failed_reply(&conversation, json!({ (FAILING_STEP): "stop" }))
            .await
            .unwrap()
            .started_reply
            .unwrap();
        let turn = settled_reply(&conversation, &started).await;
        assert_eq!(
            turn.state,
            swage_storage::TurnState::Failed,
            "{slot:?} {position:?}"
        );
        assert_eq!(turn.failure_message.as_deref(), Some(FAILURE));
        assert!(turn.assistant_response.is_none());
        assert_eq!(conversation.requests.lock().unwrap().len(), requests);
        let detail = crate::service::ConversationService::new(
            conversation.storage.clone(),
            conversation.storage.clone(),
        )
        .get_thread_detail(turn.thread_id)
        .await
        .unwrap();
        assert_eq!(detail.messages.len(), 1);
        assert_eq!(detail.messages[0].failure_message.as_deref(), Some(FAILURE));

        // The hooks at `turn_end` are handed the turn and the state it
        // settled in.
        let seen = format!("ended {} failed", turn.id);
        let ended = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                let handed = conversation
                    .storage
                    .list_audit_events()
                    .await
                    .unwrap()
                    .into_iter()
                    .any(|event| {
                        event.event_kind == "plugin_hook_answer_unused"
                            && event.metadata["point"] == "turn_end"
                            && event.metadata["problem"]
                                .as_str()
                                .is_some_and(|problem| problem.contains(&seen))
                    });
                if handed {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            ended.is_ok(),
            "the turn_end hook sees the {slot:?} {position:?} stop"
        );

        let visits = step_visits(&conversation, turn.id).await;
        assert_eq!(visits.len(), 1);
        assert_eq!(visits[0]["failure_action"], "stop");
        assert_eq!(visits[0]["reported"], true);
        assert_eq!(visits[0]["stopped"], true);
        assert_eq!(visits[0]["notice"], FAILURE);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_failure_policy_refuses_unknown_or_body_steps_and_invalid_actions() {
    let conversation =
        conversation_with_failing_step(Some((TurnSlot::ModelCall, StepPosition::Before))).await;
    for policy in [
        json!({ "missing_step": "stop" }),
        json!({ "model_call": "stop" }),
        json!({ (FAILING_STEP): "ignore" }),
    ] {
        let result = prepare_failed_reply(&conversation, policy).await;
        assert!(matches!(result, Err(ReplyControlError::Failed(_))));
    }
    assert_eq!(
        ThreadStore::list_by_session(conversation.storage.as_ref(), conversation.session_id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(conversation.requests.lock().unwrap().len(), 1);
    let records = invocations(&conversation).await;
    assert_eq!(
        records
            .iter()
            .filter(|event| event["outcome"] == "fresh_reply_not_started")
            .count(),
        2
    );
    assert_eq!(
        records
            .iter()
            .filter(|event| event["outcome"] == "failed")
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_failure_stops_tool_dispatch_and_keeps_the_call_outcome() {
    use swage_protocol::client::conversation::ToolOutcome;
    use swage_storage::ToolCallStore;

    for (position, outcome) in [
        (StepPosition::Before, ToolOutcome::Refused),
        (StepPosition::After, ToolOutcome::Succeeded),
    ] {
        let conversation =
            conversation_with_failing_step(Some((TurnSlot::ToolDispatch, position))).await;
        let started = prepare_failed_reply(&conversation, json!({ (FAILING_STEP): "stop" }))
            .await
            .unwrap()
            .started_reply
            .unwrap();
        let turn = settled_reply(&conversation, &started).await;
        assert_eq!(turn.state, swage_storage::TurnState::Failed);
        assert_eq!(turn.failure_message.as_deref(), Some(FAILURE));
        assert_eq!(turn.assistant_response.as_deref(), Some("Working."));
        let calls = conversation
            .storage
            .list_tool_calls_by_turn(turn.id)
            .await
            .unwrap();
        assert_eq!(calls.len(), 1, "the second call did not run");
        assert_eq!(calls[0].execution.unwrap().outcome, outcome);
        assert_eq!(
            conversation.requests.lock().unwrap().len(),
            2,
            "no later provider round"
        );
        let visit = &step_visits(&conversation, turn.id).await[0];
        assert_eq!(visit["stopped"], true);
        assert_eq!(visit["site"], "tool_dispatch");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_failure_notice_masks_secrets_and_uses_a_generic_reason_for_host_failures() {
    use crate::turn_graph::{
        execution::StepInvocation,
        steps::{StepFailure, StepFailurePlan, StepRecord, record_step},
    };
    use swage_protocol::client::turn_graph::StepFailureAction;

    let conversation = conversation().await;
    let turn = conversation
        .storage
        .list_turns_by_thread(conversation.thread_id)
        .await
        .unwrap()
        .remove(0);
    let secret = "example-suppressed-value-4815";
    let secret_file = conversation.state.config_root.join("fixture-credential");
    std::fs::write(&secret_file, secret).unwrap();
    conversation
        .state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "Fixture".into(),
            material_kind: "text".into(),
            owner_kind: "operator".into(),
            backend_kind: crate::secret::FILE_BACKEND.into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: None,
            external_reference: Some(secret_file.display().to_string()),
            details: Default::default(),
        })
        .await
        .unwrap();
    let graph = conversation.state.turn_graph.active();
    let plan = StepFailurePlan::validate(
        graph.clone(),
        [("redo_tell".into(), StepFailureAction::Report)].into(),
    )
    .unwrap()
    .unwrap();
    let policy = plan.into_policy();
    let step = graph
        .graph
        .steps
        .iter()
        .find(|step| step.id == "redo_tell")
        .unwrap();
    for failure in [
        StepFailure::told(
            format!("internal step account contains {secret}"),
            format!("Cannot use {secret}."),
        ),
        StepFailure::host("Failed to initialise the internal filler."),
    ] {
        record_step(
            &conversation.state,
            StepInvocation {
                graph_revision: graph.revision,
                step,
            },
            StepRecord {
                source: None,
                session_id: conversation.session_id,
                turn_id: turn.id,
                site: "model_call",
                implementation: Some("plugin redo"),
                fallback: None,
                location: None,
                input: None,
                failures: Some(&policy),
                cancellation: None,
            },
            Err(failure),
        )
        .await
        .unwrap();
    }
    let turn = conversation
        .storage
        .get_turn(turn.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        turn.step_failure_notices,
        [
            "Cannot use [REDACTED_SECRET].",
            "A step for this reply failed.",
        ]
    );
    let events = conversation
        .storage
        .list_audit_events_by_session(conversation.session_id)
        .await
        .unwrap();
    let recorded = events
        .iter()
        .filter(|event| event.metadata["reported"] == true)
        .collect::<Vec<_>>();
    assert_eq!(recorded.len(), 2);
    assert!(
        recorded
            .iter()
            .all(|event| !event.metadata.to_string().contains(secret))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_failure_policy_ignores_an_unselected_failure_and_a_selected_step_that_succeeds() {
    let conversation =
        conversation_with_failing_step(Some((TurnSlot::ModelCall, StepPosition::Before))).await;
    let started = prepare_failed_reply(&conversation, json!({ "redo_tell": "stop" }))
        .await
        .unwrap()
        .started_reply
        .unwrap();
    let turn = settled_reply(&conversation, &started).await;
    assert_eq!(turn.state, swage_storage::TurnState::Completed);
    assert!(turn.failure_message.is_none());
    assert!(turn.step_failure_notices.is_empty());
}

/// Whose work a fresh reply is stands on the record before the reply begins,
/// so what it starts finds it, and an agent that stops waiting on its
/// control takes nothing from the account. The reply keeps that agent's
/// limits.
#[tokio::test(flavor = "multi_thread")]
async fn a_fresh_reply_an_agent_asked_for_is_its_work_before_it_begins() {
    use swage_storage::store::SessionStore;

    let conversation = conversation().await;
    let state = conversation.state.clone();
    let reply = conversation
        .storage
        .list_messages_by_thread(conversation.thread_id)
        .await
        .unwrap()
        .into_iter()
        .find(|message| message.role == Role::Assistant)
        .unwrap();
    let topic = conversation.storage.general_scope().await.unwrap();
    let agents_session = conversation
        .storage
        .create_session(new_session(topic.id))
        .await
        .unwrap()
        .id;
    let agent: RouteCaller = crate::config_change::AgentCaller {
        tool: "conversation_turn",
        session_id: agents_session,
        agent_id: "gateway".into(),
        turn_id: None,
        access: None,
        reply_control: None,
    }
    .into();
    let (events, mut heard) = mpsc::unbounded_channel();
    state
        .listen_to_session(conversation.session_id, events)
        .await;

    let begun = async {
        loop {
            if let crate::websocket::ServerEvent::TurnStarted { turn_id, .. } =
                heard.recv().await.expect("the reply begins")
            {
                break turn_id;
            }
        }
    };
    let asked = invoke(
        &state,
        &agent,
        ReplyControlCall {
            session_id: conversation.session_id,
            message_id: reply.id,
            plugin: "redo",
            control: "redo",
            request: InvokeReplyControlRequest {
                revision: 1,
                text: None,
            },
        },
    );
    // The agent stops waiting as soon as the reply begins.
    let turn_id = tokio::select! {
        biased;
        turn_id = begun => turn_id,
        asked = asked => asked
            .expect("the control runs")
            .started_reply
            .expect("a reply was started")
            .turn_id,
    };
    let behind = crate::work_behind::kept(&state, crate::work_behind::TURN, turn_id)
        .await
        .unwrap()
        .expect("kept before the reply begins");
    assert_eq!(behind.sessions, [agents_session]);
    let turn = conversation.storage.get_turn(turn_id).await.unwrap();
    assert_eq!(
        turn.unwrap().attribution.limits_handed_on,
        agent.limits().await.stored(),
        "the reply is held to what the agent had"
    );
    let acts: Vec<_> = conversation
        .storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.event_kind == crate::stand_in::EVENT_KIND)
        .collect();
    assert_eq!(acts.len(), 1);
    assert_eq!(acts[0].entity_id, reply.id.to_string());
}
