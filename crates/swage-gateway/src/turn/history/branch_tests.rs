use std::sync::Arc;

use swage_core::{Role, ToolReplayPart, compact_tool_result_for_model};
use swage_protocol::client::conversation::{
    ConversationBranchResponse, CreateConversationBranchRequest, ToolExecution,
};
use swage_storage::model::{AppendMessage, NewTurn, TurnState};
use swage_storage::sqlite::SqliteStorage;
use swage_storage::store::{MessageStore, ToolCallStore, TurnQueueStore, TurnStore};
use swage_storage::{
    Message, MessageOrigin, NewQueuedTurnInput, NewToolCall, QueuedInputAdmission,
    QueuedMessageRefusal,
};
use uuid::Uuid;

use super::rebuild_thread_history_messages;
use crate::service::ConversationService;

async fn conversation() -> (Arc<SqliteStorage>, ConversationService, Uuid, Uuid) {
    conversation_in(Arc::new(SqliteStorage::in_memory().expect("storage"))).await
}

async fn conversation_in<S: swage_storage::Storage + swage_storage::TopicStore + 'static>(
    storage: Arc<S>,
) -> (Arc<S>, ConversationService, Uuid, Uuid) {
    let service = ConversationService::new(storage.clone(), storage.clone());
    let session_id = service
        .create_conversation()
        .await
        .expect("conversation")
        .id;
    let root = service.get_conversation(session_id).await.expect("root");
    (storage, service, session_id, root.root_thread_id)
}

async fn branch_from(
    service: &ConversationService,
    session: Uuid,
    thread: Uuid,
    message: Uuid,
) -> ConversationBranchResponse {
    service
        .create_branch(
            session,
            CreateConversationBranchRequest {
                thread_id: thread,
                from_message_id: message,
                before: None,
            },
        )
        .await
        .expect("branch")
}

#[tokio::test(flavor = "multi_thread")]
async fn inherited_queued_input_settles_in_branches_without_erasing_lineage() {
    check_inherited_input(SqliteStorage::in_memory().unwrap()).await;
    check_inherited_input(crate::test_support::MockStorage::new()).await;
}

async fn check_inherited_input(
    storage: impl swage_storage::Storage + swage_storage::TopicStore + 'static,
) {
    let (storage, service, session, root) = conversation_in(Arc::new(storage)).await;
    let accepted_client_id = Uuid::new_v4();
    let vetoed_client_id = Uuid::new_v4();
    for (content, client_id) in [
        ("Input before rewrite", accepted_client_id),
        ("Input vetoed by a hook", vetoed_client_id),
    ] {
        storage
            .enqueue_turn_input(NewQueuedTurnInput {
                session_id: session,
                thread_id: root,
                client_id: Some(client_id),
                content: content.into(),
                origin: MessageOrigin::User,
                attended: true,
                own_turn: false,
                delivery_targets: Vec::new(),
                requested_model: None,
                turn_options: None,
                skill_names: Vec::new(),
                attachments: Vec::new(),
                schedule_run_id: None,
                channel_message_ids: Vec::new(),
                limits_handed_on: None,
            })
            .await
            .expect("enqueue");
    }
    let drain = storage
        .drain_queued_turn_inputs(session, "gateway")
        .await
        .expect("drain")
        .expect("queued turn");
    let admitted = &drain.messages[0];
    let vetoed = &drain.messages[1];
    let branch_point = branch_from(&service, session, root, vetoed.id).await;
    let branch = service
        .get_thread_detail(branch_point.child_thread_id)
        .await
        .expect("branch before admission");
    assert_eq!(branch.messages[0].client_id, Some(accepted_client_id));
    assert_eq!(branch.messages[1].client_id, Some(vetoed_client_id));
    let nested = branch_from(&service, session, branch.id, branch.messages[1].id).await;
    assert!(
        rebuild_thread_history_messages(storage.as_ref(), branch.id)
            .await
            .expect("history before admission")
            .is_empty()
    );

    storage
        .refuse_queued_message(vetoed.id, QueuedMessageRefusal::Discarded, "vetoed")
        .await
        .expect("veto")
        .expect("existing awaiting input");
    storage
        .settle_queued_input(
            drain.turn.id,
            QueuedInputAdmission::Admitted(vec![(admitted.id, "Canonical input".into())]),
        )
        .await
        .expect("admit");

    let conversation = service
        .get_conversation(session)
        .await
        .expect("readable root");
    assert_eq!(conversation.root_thread_id, root);
    let list = service.list_branches(session).await.expect("branch list");
    assert_eq!(list.branches.len(), 2);
    for lineage in [branch_point, nested] {
        let thread = service
            .get_thread_detail(lineage.child_thread_id)
            .await
            .expect("readable branch");
        let edge = thread.branch.expect("retained lineage");
        assert_eq!(edge.parent_thread_id, lineage.parent_thread_id);
        assert_eq!(
            edge.branched_from_message_id,
            lineage.branched_from_message_id
        );
        assert!(edge.branched_from_preview.is_none());
        assert_eq!(thread.messages.len(), 1);
        if thread.id == branch.id {
            assert_eq!(thread.messages[0].id, branch.messages[0].id);
        }
        assert_eq!(thread.messages[0].client_id, Some(accepted_client_id));
        assert_eq!(thread.messages[0].content, "Canonical input");
        let history = rebuild_thread_history_messages(storage.as_ref(), thread.id)
            .await
            .expect("history after admission");
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].role(), Role::User);
        assert_eq!(history[0].text_content(), "Canonical input");
    }
}

async fn append_user(
    storage: &SqliteStorage,
    thread: Uuid,
    turn: Option<Uuid>,
    content: &str,
) -> Message {
    storage
        .append_message(AppendMessage {
            turn_id: turn,
            ..swage_storage::fixtures::append_message(thread, Role::User, content)
        })
        .await
        .expect("user message")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_branch_keeps_the_retry_link_between_its_own_copies() {
    let (storage, service, session, root) = conversation().await;
    let request = "read the file";
    let mut first = None;
    for _ in 0..2 {
        let turn = storage
            .create_turn(NewTurn {
                thread_id: root,
                agent_id: "gateway".into(),
                user_input: Some(request.into()),
                state: TurnState::Processing,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        if let Some(original) = first {
            storage
                .update_inbound_audit(
                    turn.id,
                    &swage_storage::InboundAudit {
                        retry_of: Some(original),
                        canonical_input: request.into(),
                        modified_by_hooks: Vec::new(),
                        submitted_inputs: vec![None],
                    },
                )
                .await
                .unwrap();
        } else {
            first = Some(turn.id);
        }
        append_user(&storage, root, Some(turn.id), request).await;
        storage
            .fail_turn(turn.id, "provider unavailable")
            .await
            .unwrap();
    }
    let later = append_user(&storage, root, None, "later").await;
    let branch = branch_from(&service, session, root, later.id)
        .await
        .child_thread_id;
    let rows = storage.list_messages_by_thread(branch).await.unwrap();
    assert_eq!(rows.len(), 3);
    for row in &rows[..2] {
        let local = row.turn_id.unwrap();
        assert_ne!(Some(local), first);
        assert_eq!(
            crate::turn::retry_source(storage.as_ref(), branch, local, request, &[])
                .await
                .unwrap(),
            first
        );
    }
    let history = rebuild_thread_history_messages(storage.as_ref(), branch)
        .await
        .unwrap();
    assert_eq!(history.len(), 2);
    assert!(history[0].text_content().starts_with(request));
    assert_eq!(history[1].text_content(), "later");
}

#[tokio::test(flavor = "multi_thread")]
async fn branching_past_a_replyless_interruption_keeps_its_successful_tool_replay() {
    let (storage, service, session, root) = conversation().await;
    let turn = storage
        .create_turn(NewTurn {
            thread_id: root,
            agent_id: "gateway".into(),
            user_input: Some("Create the artefact".into()),
            state: TurnState::Processing,
            parent_turn_id: None,
        })
        .await
        .expect("turn");
    let request = append_user(&storage, root, Some(turn.id), "Create the artefact").await;
    let successful_call = NewToolCall {
        execution: Some(ToolExecution::succeeded()),
        turn_id: turn.id,
        agent_id: "gateway".into(),
        call_id: "create-artefact".into(),
        tool: "write_file".into(),
        arguments: r#"{"path":"artefact.txt"}"#.into(),
        result: Some("Wrote artefact.txt".into()),
        model_result: Some(compact_tool_result_for_model("Wrote artefact.txt", false)),
        status: Some("success".into()),
        duration_ms: None,
        truncated: false,
        total_bytes: None,
        provider_round: 1,
        position: 0,
        parent_call_id: None,
        display_summary: None,
    };
    storage
        .create_tool_call(successful_call.clone())
        .await
        .expect("successful call");
    storage
        .create_tool_call(NewToolCall {
            call_id: "raw-result-only".into(),
            result: Some("Only in the turn record".into()),
            model_result: None,
            position: 1,
            ..successful_call
        })
        .await
        .expect("call without a model-safe result");
    storage
        .interrupt_turn_for_shutdown(turn.id, crate::shutdown::TURN_SHUTDOWN_REASON)
        .await
        .expect("interrupt");
    let later = append_user(&storage, root, None, "Continue from here").await;

    let earlier = branch_from(&service, session, root, request.id).await;
    let history = rebuild_thread_history_messages(storage.as_ref(), earlier.child_thread_id)
        .await
        .expect("history at the request");
    assert_eq!(history.len(), 1, "the work lay after this branch point");

    let later = branch_from(&service, session, root, later.id).await;
    let detail = service
        .get_thread_detail(later.child_thread_id)
        .await
        .expect("branch");
    assert!(detail.messages.iter().all(|message| message.role == "user"));
    let calls: Vec<_> = detail.messages[0].tool_calls().collect();
    let [call, raw_call] = calls.as_slice() else {
        panic!("expected both tool calls on the interrupted request");
    };
    assert_eq!(call.execution, Some(ToolExecution::succeeded()));
    assert_eq!(call.result, Some(serde_json::json!("Wrote artefact.txt")));
    assert_eq!(raw_call.call_id, "raw-result-only");
    let history = rebuild_thread_history_messages(storage.as_ref(), later.child_thread_id)
        .await
        .expect("history past the interruption");
    assert_eq!(
        history.last().expect("later request").text_content(),
        "Continue from here"
    );
    let replay = history
        .iter()
        .filter_map(|message| message.tool_replay())
        .flatten()
        .collect::<Vec<_>>();
    assert!(matches!(
        replay.as_slice(),
        [ToolReplayPart::ToolCall { call_id, .. }, ToolReplayPart::ToolResult { call_id: result_id, content, is_error: false, .. }]
            if call_id == "create-artefact" && result_id == call_id && content.contains("Wrote artefact.txt")
    ));
}
