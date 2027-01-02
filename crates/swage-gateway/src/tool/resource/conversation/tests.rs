//! A conversation started, stopped and deleted by an agent, as the sidebar
//! and the conversation view do it.

use serde_json::json;
use swage_core::ToolError;

use super::super::tests::{
    context, resource_tool, told_the_session_changed, told_the_sessions_material_changed,
};
use crate::test_support::make_state_with_session;

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_starts_and_deletes_another_conversation() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let tool = resource_tool("conversation");
    let context = context(&state, session_id);

    let created = tool
        .execute(json!({"operation": "create_conversation"}), &context)
        .await
        .expect("a conversation is started");
    let other = created["id"].as_str().expect("an id").to_owned();
    assert_ne!(other, session_id.to_string());

    let read = tool
        .execute(
            json!({"operation": "get_conversation", "path": {"id": other}}),
            &context,
        )
        .await
        .expect("the new conversation reads");
    assert_eq!(read["id"], other.as_str());

    tool.execute(
        json!({"operation": "delete_conversation", "path": {"id": other}}),
        &context,
    )
    .await
    .expect("the other conversation is deleted");
    assert!(
        state
            .storage
            .get_session(other.parse().unwrap())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_cannot_stop_or_delete_its_own_conversation() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let tool = resource_tool("conversation");
    let context = context(&state, session_id);

    for (operation, words) in [
        ("cancel_conversation_turn", "end your reply"),
        ("delete_conversation", "cannot be deleted while it runs"),
    ] {
        let error = tool
            .execute(
                json!({"operation": operation, "path": {"id": session_id}}),
                &context,
            )
            .await
            .expect_err(operation);
        assert!(
            matches!(&error, ToolError::BeforeExecution { .. }),
            "{operation}: {error:?}"
        );
        assert!(error.to_string().contains(words), "{operation}: {error}");
    }
    assert!(
        state
            .storage
            .get_session(session_id)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_attaches_reference_material_to_a_conversation() {
    let (state, session_id) = super::super::tests::sqlite_state_with_session().await;
    let tool = resource_tool("conversation");
    let context = context(&state, session_id);

    let created = tool
        .execute(
            json!({"operation": "create_material", "body": {
                "scope_kind": "session",
                "session_id": session_id,
                "title": "Notes",
                "relative_path": "notes.md",
                "content_text": "The meeting moved to Friday.",
            }}),
            &context,
        )
        .await
        .expect("the material is attached");
    let listed = tool
        .execute(
            json!({"operation": "list_session_materials", "path": {"id": session_id}}),
            &context,
        )
        .await
        .expect("the conversation's material");
    assert!(
        listed["materials"]
            .as_array()
            .expect("a list")
            .iter()
            .any(|material| material["id"] == created["id"]),
        "{listed}"
    );
}

/// The composer lists the conversation's material and reads it again on
/// the gateway's signal that the material changed. No message carries the
/// list: each turn reads what is attached when it runs, so material an
/// agent removes is out of the next turn whatever a composer still shows.
#[tokio::test(flavor = "multi_thread")]
async fn material_an_agent_attaches_or_removes_is_told_to_the_open_conversation_and_leaves_its_turns()
 {
    let (state, session_id) = super::super::tests::sqlite_state_with_session().await;
    let tool = resource_tool("conversation");
    let context = context(&state, session_id);
    let mut events = state.broadcast.subscribe();
    let mut session_signals = state.broadcast.subscribe();
    let carried_by_the_next_turn = || async {
        let session = state
            .storage
            .get_session(session_id)
            .await
            .unwrap()
            .expect("the session");
        let topic = state
            .topic_store
            .get(session.topic_id)
            .await
            .unwrap()
            .expect("its topic");
        crate::material::load_reference_materials(
            &state.storage,
            session_id,
            &topic,
            swage_context::materials::MaterialReach::ReadByTool,
            crate::material::MaterialQuoting::AUTHORED,
        )
        .await
        .is_some()
    };

    let created = tool
        .execute(
            json!({"operation": "create_material", "body": {
                "scope_kind": "session",
                "session_id": session_id,
                "title": "Agenda",
                "relative_path": "agenda.txt",
                "mime_type": "text/plain",
                "content_text": "Budget first.",
            }}),
            &context,
        )
        .await
        .expect("the material is attached");
    assert!(
        told_the_sessions_material_changed(&mut events, session_id),
        "a composer open on the conversation is told of the new material"
    );
    assert!(carried_by_the_next_turn().await);

    tool.execute(
        json!({"operation": "list_session_materials", "path": {"id": session_id}}),
        &context,
    )
    .await
    .expect("the conversation's material");
    assert!(
        !told_the_sessions_material_changed(&mut events, session_id),
        "a reading changes nothing, and tells no view to read again"
    );

    tool.execute(
        json!({"operation": "archive_material", "path": {"id": created["id"]}}),
        &context,
    )
    .await
    .expect("the material is removed");
    assert!(
        told_the_sessions_material_changed(&mut events, session_id),
        "a composer open on the conversation is told the material has gone"
    );
    assert!(
        !carried_by_the_next_turn().await,
        "a turn after the removal carries none of it"
    );
    assert!(
        !told_the_session_changed(&mut session_signals, session_id),
        "a change to the material has no session list, effort or preset read again"
    );
}

/// What a composer reads when its conversation's material changes is the
/// titles of what is attached now, with no material's text and nothing
/// that was removed or moved elsewhere.
#[tokio::test(flavor = "multi_thread")]
async fn the_list_a_composer_reads_names_what_is_attached_now_without_its_text() {
    let (state, session_id) = super::super::tests::sqlite_state_with_session().await;
    let tool = resource_tool("conversation");
    let context = context(&state, session_id);
    let attach = |title: &'static str| {
        let tool = tool.clone();
        let context = context.clone();
        async move {
            tool.execute(
                json!({"operation": "create_material", "body": {
                    "scope_kind": "session",
                    "session_id": session_id,
                    "title": title,
                    "relative_path": format!("{title}.txt"),
                    "mime_type": "text/plain",
                    "content_text": "The whole text of the file.",
                }}),
                &context,
            )
            .await
            .expect("the material is attached")["id"]
                .clone()
        }
    };
    let attached = || async {
        serde_json::to_value(
            crate::material::list_attached_materials(&state, session_id)
                .await
                .expect("what is attached"),
        )
        .unwrap()
    };

    let agenda = attach("Agenda").await;
    let minutes = attach("Minutes").await;
    let moved = attach("Budget").await;
    assert_eq!(
        attached().await,
        json!({"materials": [
            {"id": agenda, "title": "Agenda"},
            {"id": minutes, "title": "Minutes"},
            {"id": moved, "title": "Budget"},
        ]}),
        "each by its id and title, and nothing else of it"
    );

    tool.execute(
        json!({"operation": "archive_material", "path": {"id": minutes}}),
        &context,
    )
    .await
    .expect("the material is removed");
    let topic_id = state.topic_store.general_scope().await.unwrap().id;
    crate::material::promote_material(
        &state,
        &crate::config_change::RouteCaller::PERSON,
        moved.as_str().unwrap().parse().unwrap(),
        crate::material::PromoteMaterialRequest {
            scope_kind: "topic".into(),
            session_id: None,
            topic_id: Some(topic_id),
            relative_path: "shared/budget.txt".into(),
        },
    )
    .await
    .expect("the material is moved to the topic");
    assert_eq!(
        attached().await,
        json!({"materials": [{"id": agenda, "title": "Agenda"}]}),
        "what was removed, and what was moved to the topic, are attached no longer"
    );
}

/// The open conversation lists its branches, so one an agent makes or
/// closes there has to reach it through the gateway's session signal.
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_an_agent_makes_or_closes_is_told_to_the_open_conversation() {
    let (state, session_id) = super::super::tests::sqlite_state_with_session().await;
    let tool = resource_tool("conversation");
    let context = context(&state, session_id);
    let call = |call: serde_json::Value| {
        let tool = tool.clone();
        let context = context.clone();
        async move { tool.execute(call, &context).await }
    };
    let other = super::super::tests::started_conversation(&state, session_id).await;
    let detail = call(json!({"operation": "get_conversation", "path": {"id": other}}))
        .await
        .expect("the conversation");
    let root: uuid::Uuid = detail["root_thread_id"].as_str().unwrap().parse().unwrap();
    let said = state
        .storage
        .create_message(swage_storage::fixtures::new_message(
            root,
            swage_core::Role::User,
            "Which way?",
            0,
        ))
        .await
        .expect("a message to branch from");
    let mut events = state.broadcast.subscribe();

    let branch = call(json!({
        "operation": "create_conversation_branch",
        "path": {"id": other},
        "body": {"thread_id": root, "from_message_id": said.id},
    }))
    .await
    .expect("a branch is made");
    assert!(
        told_the_session_changed(&mut events, other),
        "a view open on the conversation is told of the new branch"
    );

    call(json!({"operation": "list_conversation_branches", "path": {"id": other}}))
        .await
        .expect("the branches");
    assert!(
        !told_the_session_changed(&mut events, other),
        "a reading changes nothing, and tells no view to read again"
    );

    let receipt = call(json!({
        "operation": "abandon_thread",
        "path": {"id": branch["child_thread_id"]},
    }))
    .await
    .expect("the branch is closed");
    let read = &receipt["open"]["arguments"];
    assert_eq!(read["operation"], "get_thread");
    assert_eq!(call(read.clone()).await.unwrap()["state"], "abandoned");
    assert!(
        told_the_session_changed(&mut events, other),
        "a view open on the conversation is told the branch is closed"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_the_conversation_is_not_offered_is_refused() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let tool = resource_tool("conversation");
    let context = context(&state, session_id);

    let error = tool
        .execute(
            json!({
                "operation": "set_conversation_model",
                "path": {"id": session_id},
                "body": {"model": "no-such-model"},
            }),
            &context,
        )
        .await
        .expect_err("an unknown model is refused");
    assert!(error.to_string().contains("no-such-model"), "{error}");
    let session = state
        .storage
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.selected_model_id, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_sets_another_conversations_effort() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let tool = resource_tool("conversation");
    let context = context(&state, session_id);
    let other = super::super::tests::started_conversation(&state, session_id).await;

    let set = tool
        .execute(
            json!({
                "operation": "set_conversation_effort",
                "path": {"id": other},
                "body": {"effort": "high"},
            }),
            &context,
        )
        .await
        .expect("the effort is set");
    assert_eq!(set["effort"], "high");

    let read = tool
        .execute(
            json!({"operation": "get_conversation_effort", "path": {"id": other}}),
            &context,
        )
        .await
        .expect("a reading");
    assert_eq!(read["effort"], "high");

    let recorded = super::super::tests::changes_by(&state, "conversation").await;
    assert!(
        recorded
            .iter()
            .any(|event| event.entity_kind == "session_effort"
                && event.session_id == Some(session_id)),
        "{recorded:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn search_opens_the_matching_branch_of_an_archived_topic_conversation() {
    use swage_core::Role;
    use swage_storage::{
        NewTopic,
        fixtures::{append_message, new_session},
    };

    let (state, caller) = super::super::tests::sqlite_state_with_session().await;
    let context = context(&state, caller);
    let tool = resource_tool("conversation");
    let topic = state
        .topic_store
        .create(NewTopic {
            name: "Repairs".into(),
            slug: "repairs".into(),
        })
        .await
        .unwrap();
    let store = &state.storage;
    let session = store
        .create_conversation_session(new_session(topic.id), None)
        .await
        .unwrap();
    let root = store.list_by_session(session.id).await.unwrap()[0].id;
    let first = store
        .append_message(append_message(
            root,
            Role::User,
            "Start here private-phrase",
        ))
        .await
        .unwrap();
    let branch = store
        .create_branch_beside(root, first.id, false, None, None)
        .await
        .unwrap();
    let thread = branch.child_thread_id;
    for i in 0..10 {
        let text = if i == 4 {
            format!(
                "{}Café [3] on Friday private-phrase{}",
                "🔩".repeat(120),
                "é".repeat(120)
            )
        } else {
            format!("Step {i}")
        };
        store
            .append_message(append_message(thread, Role::User, text))
            .await
            .unwrap();
    }
    store
        .append_message(append_message(root, Role::Assistant, "CAFE 3"))
        .await
        .unwrap();
    store
        .archive_inactive_sessions(chrono::Utc::now() + chrono::Duration::days(1), &[caller])
        .await
        .unwrap();
    store
        .registered_secret_values()
        .replace(vec!["private-phrase".into()]);

    let search = |text: &str| json!({"operation":"search_conversations","query":{"text":text}});
    let page = tool.execute(search("CAFÉ [3]"), &context).await.unwrap();
    assert_eq!(page["matches"].as_array().unwrap().len(), 1);
    let hit = &page["matches"][0];
    assert_eq!(hit["thread_id"], json!(thread));
    assert_eq!(hit["session_id"], json!(session.id));
    assert_eq!(hit["topic_id"], json!(topic.id));
    assert_eq!(hit["archived"], true);
    assert!(
        hit["opening_message"]
            .as_str()
            .unwrap()
            .starts_with("Start here")
    );
    assert!(!page.to_string().contains("private-phrase"));
    let original = tool.execute(search("Start here"), &context).await.unwrap();
    assert_eq!(original["matches"].as_array().unwrap().len(), 1);
    assert_eq!(original["matches"][0]["message_id"], json!(first.id));
    assert_eq!(hit["speaker"], "user");
    assert!(hit["timestamp"].is_string());
    let excerpt = hit["excerpt"].as_str().unwrap();
    assert!(excerpt.contains("Café [3] on Friday"));
    assert!(excerpt.starts_with('…') && excerpt.ends_with('…'));
    assert!(!excerpt.contains("private-phrase"));
    assert_eq!(
        tool.execute(search("private-phr"), &context).await.unwrap()["matches"],
        json!([])
    );

    let opened = hit["open"]["arguments"].clone();
    assert_eq!(opened["path"]["id"], json!(thread));
    let passage = tool.execute(opened.clone(), &context).await.unwrap();
    assert_eq!(passage["message"]["id"], hit["message_id"]);
    assert!(
        passage["content"]
            .as_str()
            .unwrap()
            .contains("Café [3] on Friday")
    );
    assert!(!passage.to_string().contains("private-phrase"));
    let on = tool
        .execute(
            json!({"operation":"get_thread","path":{"id":thread},
                "view":{"message_id":hit["message_id"],"detail":"speech"}}),
            &context,
        )
        .await
        .unwrap();
    assert_eq!(on["branch"]["parent_thread_id"], json!(root));
    assert_eq!(on["messages"][0]["id"], hit["message_id"]);
    assert_eq!(on["messages"][5]["content"], "Step 9");
    let mut elsewhere = opened;
    elsewhere["path"]["id"] = json!(root);
    assert!(tool.execute(elsewhere, &context).await.is_err());
    let whole = tool
        .execute(
            json!({"operation":"get_thread","path":{"id":thread}}),
            &context,
        )
        .await
        .unwrap();
    assert_eq!(whole["messages"].as_array().unwrap().len(), 11);
    // The other thread holds a message this one does not, so the answer
    // leads to it.
    let others = tool
        .execute(whole["other_threads"]["arguments"].clone(), &context)
        .await
        .unwrap();
    assert_eq!(others["branches"][0]["parent_thread_id"], json!(root));
}

#[tokio::test(flavor = "multi_thread")]
async fn search_names_conversations_without_typed_openings_by_their_visible_preview() {
    use swage_core::Role;
    use swage_storage::{
        MessageOrigin, NewSession, SessionOrigin,
        fixtures::{append_message, new_session},
    };
    use uuid::Uuid;

    let (state, caller) = super::super::tests::sqlite_state_with_session().await;
    let context = context(&state, caller);
    let tool = resource_tool("conversation");
    let store = &state.storage;
    let general = state.topic_store.general_scope().await.unwrap();
    let cases = [
        (
            SessionOrigin::ScheduleRun {
                schedule_id: Uuid::new_v4(),
            },
            MessageOrigin::Schedule,
            "Morning check",
        ),
        (
            SessionOrigin::WorkflowWorker {
                run_id: Uuid::new_v4(),
            },
            MessageOrigin::Workflow,
            "Stock report",
        ),
        (
            SessionOrigin::Delegation {
                parent_session_id: caller,
            },
            MessageOrigin::Delegation,
            "Parts found",
        ),
        (
            SessionOrigin::Direct,
            MessageOrigin::User,
            "Picture described",
        ),
    ];
    let mut expected = Vec::new();
    for (origin, author, label) in cases {
        let session = store
            .create_conversation_session(
                NewSession {
                    origin,
                    ..new_session(general.id)
                },
                None,
            )
            .await
            .unwrap();
        let thread = store.list_by_session(session.id).await.unwrap()[0].id;
        let mut opening = append_message(thread, Role::User, "Check the workshop");
        opening.origin = author;
        if author == MessageOrigin::User {
            opening.content.clear();
            opening
                .attachments
                .push(json!({"kind":"image_url","url":"https://example.org/workshop.png"}));
        }
        store.append_message(opening).await.unwrap();
        store
            .append_message(append_message(
                thread,
                Role::Assistant,
                "Found the brass hinge",
            ))
            .await
            .unwrap();
        store
            .append_message(append_message(
                thread,
                Role::Assistant,
                format!("{label} {} workshop-secret", "x".repeat(70 - label.len())),
            ))
            .await
            .unwrap();
        let mut notice = append_message(thread, Role::User, "Background notice");
        notice.origin = MessageOrigin::Platform;
        store.append_message(notice).await.unwrap();
        expected.push((session.id, label));
    }
    store
        .registered_secret_values()
        .replace(vec!["workshop-secret".into()]);
    let search = |text: &str| json!({"operation":"search_conversations","query":{"text":text}});
    let page = tool.execute(search("brass hinge"), &context).await.unwrap();
    let hits = page["matches"].as_array().unwrap();
    assert_eq!(hits.len(), expected.len());
    for (id, label) in expected {
        let hit = hits
            .iter()
            .find(|hit| hit["session_id"] == json!(id))
            .unwrap();
        assert!(hit.get("opening_message").is_none());
        let preview = hit["message_preview"].as_str().unwrap();
        assert!(preview.starts_with(label), "{hit}");
        assert!(!preview.contains("worksh"), "{preview}");
    }
    assert_eq!(
        tool.execute(search("workshop-sec"), &context)
            .await
            .unwrap()["matches"],
        json!([])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn search_finds_the_reply_and_its_visible_tool_result_only() {
    use swage_core::Role;
    use swage_storage::{
        NewToolCall, NewTurn, TurnState,
        fixtures::{append_message, new_session},
    };

    let (state, caller) = super::super::tests::sqlite_state_with_session().await;
    let context = context(&state, caller);
    let tool = resource_tool("conversation");
    let store = &state.storage;
    let general = state.topic_store.general_scope().await.unwrap();
    let session = store
        .create_conversation_session(new_session(general.id), None)
        .await
        .unwrap();
    let thread = store.list_by_session(session.id).await.unwrap()[0].id;
    let turn = store
        .create_turn(NewTurn {
            thread_id: thread,
            agent_id: session.agent_id.clone(),
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let line = format!(
        "start of file {} booking {} Delivery\nMonday parcel-secret {} hidden-ending",
        "a".repeat(4000),
        "b".repeat(150),
        "c".repeat(1472)
    );
    let lookup = NewToolCall {
        turn_id: turn.id,
        agent_id: session.agent_id,
        call_id: "lookup-1".into(),
        tool: "lookup".into(),
        arguments: json!({"query":"argument only"}).to_string(),
        result: Some(json!({"lines":[line]}).to_string()),
        model_result: Some("replay only".into()),
        execution: None,
        status: Some("success".into()),
        duration_ms: None,
        truncated: false,
        total_bytes: None,
        provider_round: 0,
        position: 0,
        parent_call_id: None,
        display_summary: None,
    };
    store.create_tool_call(lookup.clone()).await.unwrap();
    store
        .create_tool_call(NewToolCall {
            call_id: "lookup-2".into(),
            position: 1,
            result: Some(json!("unrelated delivery").to_string()),
            ..lookup.clone()
        })
        .await
        .unwrap();
    store
        .create_tool_call(NewToolCall {
            provider_round: 1,
            result: Some(json!("later round").to_string()),
            ..lookup.clone()
        })
        .await
        .unwrap();
    store
        .create_tool_call(NewToolCall {
            call_id: "history".into(),
            tool: "conversation".into(),
            arguments: json!({"operation":"search_conversations","query":{"text":"monday"}})
                .to_string(),
            result: Some(json!({"matches":[{"excerpt":"Monday echo"}]}).to_string()),
            position: 2,
            ..lookup.clone()
        })
        .await
        .unwrap();
    let explain = json!({"operation":"get_thread","explain":true});
    let explanation = tool.execute(explain.clone(), &context).await.unwrap();
    for (position, id, name, arguments, result, status) in [
        (3, "guide", "conversation", explain, explanation, "success"),
        (
            4,
            "missing",
            "conversation",
            json!({"operation":"get_thread"}),
            json!({"error":"The requested thread is unavailable"}),
            "error",
        ),
        (
            5,
            "failed-read",
            "tool_result_read",
            json!({}),
            json!("The reference was malformed"),
            "error",
        ),
    ] {
        store
            .create_tool_call(NewToolCall {
                call_id: id.into(),
                tool: name.into(),
                arguments: arguments.to_string(),
                result: Some(result.to_string()),
                status: Some(status.into()),
                position,
                ..lookup.clone()
            })
            .await
            .unwrap();
    }
    let mut reply = append_message(thread, Role::Assistant, "Expected Monday");
    reply.turn_id = Some(turn.id);
    let reply = store.append_message(reply).await.unwrap();
    store
        .update_turn_state(turn.id, TurnState::Completed)
        .await
        .unwrap();
    store
        .registered_secret_values()
        .replace(vec!["parcel-secret".into()]);

    let search = |text: &str| json!({"operation":"search_conversations","query":{"text":text}});
    let page = tool.execute(search("monday"), &context).await.unwrap();
    let hits = page["matches"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["speaker"], "assistant");
    assert_eq!(hits[1]["speaker"], "tool");
    assert_eq!(hits[1]["tool"], "lookup");
    assert!(
        hits[1]["excerpt"]
            .as_str()
            .unwrap()
            .contains("Delivery\nMonday")
    );
    for hit in hits {
        assert_eq!(hit["message_id"], json!(reply.id));
        assert!(hit.get("topic_id").is_none());
    }
    assert!(!page.to_string().contains("parcel-secret"));
    assert_eq!(hits[1]["call_id"], "lookup-1");
    let first = hits[1]["open"]["arguments"].clone();
    let open = |call: &serde_json::Value, text: &str| {
        json!({
            "operation":"get_thread", "path":{"id":thread},
            "view":{"message_id":reply.id,"call":call,"find":text}
        })
    };
    // A value registered since the search now crosses the edge of the
    // longer passage. Neither a partial quote nor a hit may reveal it.
    store
        .registered_secret_values()
        .replace(vec!["parcel-secret".into(), "hidden-ending".into()]);
    for (id, words) in [
        ("guide", "call_id` can repeat"),
        ("missing", "thread is unavailable"),
        ("failed-read", "reference was malformed"),
    ] {
        let page = tool.execute(search(words), &context).await.unwrap();
        let hits = page["matches"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{page}");
        assert_eq!(hits[0]["call_id"], id);
        let opened = tool
            .execute(hits[0]["open"]["arguments"].clone(), &context)
            .await
            .unwrap();
        assert!(opened.to_string().contains(words));
    }
    let detail = tool.execute(first.clone(), &context).await.unwrap();
    assert_eq!(detail["call"]["call_id"], "lookup-1");
    let passage = detail["result"].as_str().unwrap();
    assert!(passage.contains("booking") && passage.contains("Delivery\nMonday"));
    assert!(!passage.contains("start of file"));
    assert!(!detail.to_string().contains("parcel-secret"));
    assert!(!passage.contains("hidden"));
    let first_call = &first["view"]["call"];
    for absent in ["unrelated", "parcel-sec", "hidden"] {
        let answer = tool
            .execute(open(first_call, absent), &context)
            .await
            .unwrap();
        assert!(answer.get("result").is_none(), "{answer}");
        assert!(answer["note"].is_string());
    }
    for invalid in [
        open(first_call, " "),
        open(&json!(99), "monday"),
        open(&json!(null), "monday"),
    ] {
        assert!(tool.execute(invalid, &context).await.is_err());
    }
    let whole = tool
        .execute(
            json!({"operation":"get_thread","path":{"id":thread}}),
            &context,
        )
        .await
        .unwrap();
    assert!(!whole.to_string().contains("start of file"));
    assert_eq!(whole["messages"][0]["tools"]["lookup"], 3);
    let indexed = tool
        .execute(
            json!({
                "operation":"get_thread","path":{"id":thread},"view":{"message_id":reply.id}
            }),
            &context,
        )
        .await
        .unwrap();
    let calls = indexed["calls"].as_array().unwrap();
    let history = calls
        .iter()
        .find(|part| part["call_id"] == "history")
        .unwrap()["number"]
        .clone();
    let mut expected = vec![
        "start of file",
        "unrelated delivery",
        "later round",
        "Monday echo",
    ];
    for part in calls
        .iter()
        .filter(|part| part["tool"] == "lookup" || part["call_id"] == "history")
    {
        let call = tool
            .execute(
                json!({
                    "operation":"get_thread","path":{"id":thread},
                    "view":{"message_id":reply.id,"call":part["number"]}
                }),
                &context,
            )
            .await
            .unwrap();
        let result = call["result"].as_str().unwrap();
        assert!(!result.contains("parcel-secret"));
        let at = expected
            .iter()
            .position(|text| result.contains(text))
            .unwrap();
        expected.remove(at);
    }
    assert!(expected.is_empty());
    // Record what the reader actually received in a newer conversation.
    // The individual call read includes an earlier search answer inside the reply.
    store
        .update_response(turn.id, "Expected Monday")
        .await
        .unwrap();
    store
        .update_structured_output(turn.id, &json!({"day":"Monday"}))
        .await
        .unwrap();
    let reader = store
        .create_conversation_session(new_session(general.id), None)
        .await
        .unwrap()
        .id;
    let reader_thread = store.list_by_session(reader).await.unwrap()[0].id;
    let reader_context = super::super::tests::context(&state, reader);
    let reading = store
        .create_turn(NewTurn {
            thread_id: reader_thread,
            agent_id: lookup.agent_id.clone(),
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let branch_request = json!({"operation":"create_conversation_branch","path":{"id":session.id},
        "body":{"thread_id":thread,"from_message_id":reply.id}});
    let branch = tool
        .execute(branch_request.clone(), &reader_context)
        .await
        .unwrap();
    let requests = [
        search("monday"),
        first,
        json!({"operation":"get_thread","path":{"id":thread},"view":{"message_id":reply.id,"call":history}}),
        json!({"operation":"get_thread","path":{"id":thread},"view":{"message_id":reply.id}}),
        json!({"operation":"get_thread","path":{"id":thread},"view":{"find":"monday"}}),
        json!({"operation":"get_thread","path":{"id":thread}}),
        json!({"operation":"get_conversation","path":{"id":session.id}}),
        json!({"operation":"list_conversations"}),
        json!({"operation":"list_recent_sessions"}),
        json!({"operation":"get_turn","path":{"id":turn.id}}),
        json!({"operation":"list_topic_sessions","path":{"topic_id":general.id}}),
        branch_request,
        json!({"operation":"abandon_thread","path":{"id":branch["child_thread_id"]}}),
        json!({"operation":"list_conversation_branches","path":{"id":session.id}}),
    ];
    let reread_position = requests.len() as i32;
    for (position, request) in requests.into_iter().enumerate() {
        let name = if request["operation"] == "get_turn" {
            "conversation_turn"
        } else {
            "conversation"
        };
        let answer = resource_tool(name)
            .execute(request.clone(), &reader_context)
            .await
            .unwrap();
        if request["operation"] == "abandon_thread" {
            assert_eq!(answer["state"], "abandoned");
            assert!(answer.get("messages").is_none());
        } else {
            assert!(answer.to_string().contains("Monday"), "{request}: {answer}");
        }
        store
            .create_tool_call(NewToolCall {
                turn_id: reading.id,
                call_id: format!("read-{position}"),
                tool: name.into(),
                arguments: request.to_string(),
                result: Some(answer.to_string()),
                position: position as i32,
                ..lookup.clone()
            })
            .await
            .unwrap();
    }
    store
        .create_tool_call(NewToolCall {
            turn_id: reading.id,
            call_id: "reread".into(),
            tool: "tool_result_read".into(),
            arguments: json!({"reference":format!("tool_call:{}:read-0:result",reading.id)})
                .to_string(),
            result: Some(json!({"output":page.to_string(),"tool":"conversation"}).to_string()),
            position: reread_position,
            ..lookup.clone()
        })
        .await
        .unwrap();
    let mut account = append_message(reader_thread, Role::Assistant, "I looked it up.");
    account.turn_id = Some(reading.id);
    let account = store.append_message(account).await.unwrap();
    store
        .update_turn_state(reading.id, TurnState::Completed)
        .await
        .unwrap();
    let again = tool
        .execute(search("monday"), &reader_context)
        .await
        .unwrap();
    assert_eq!(again, page);
    let read_back = tool
        .execute(
            json!({"operation":"get_thread","path":{"id":reader_thread},"view":{"message_id":account.id,"call":3}}),
            &reader_context,
        )
        .await
        .unwrap();
    assert!(read_back.to_string().contains("Monday echo"));
    for hidden in ["argument only", "replay only", "parcel-sec", "Monday echo"] {
        assert_eq!(
            tool.execute(search(hidden), &context).await.unwrap()["matches"],
            json!([])
        );
    }

    // Register a value after reading the branch but before searching it.
    // Neither an excerpt nor a match may show what is now a secret.
    let anchor = store
        .append_message(append_message(
            thread,
            Role::User,
            format!("{}amber-ending", "x".repeat(75)),
        ))
        .await
        .unwrap();
    let child = store
        .create_branch_beside(thread, anchor.id, false, None, None)
        .await
        .unwrap()
        .child_thread_id;
    let turn = store
        .create_turn(NewTurn {
            thread_id: child,
            agent_id: lookup.agent_id.clone(),
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    store
        .create_tool_call(NewToolCall {
            turn_id: turn.id,
            result: Some(json!("parcel amber-ending").to_string()),
            ..lookup
        })
        .await
        .unwrap();
    let mut reply = append_message(child, Role::Assistant, "Delivered");
    reply.turn_id = Some(turn.id);
    let reply = store.append_message(reply).await.unwrap();
    for text in ["parcel", "amber"] {
        store.registered_secret_values().replace(vec![]);
        let query = swage_protocol::client::conversation::ThreadQuery {
            around_message_id: Some(reply.id),
            around_call_id: Some("lookup-1".into()),
            text: Some(text.into()),
        };
        let focused = crate::handlers::conversations::REGISTER_DURING_READ
            .scope(
                "amber-ending".into(),
                crate::handlers::conversations::get_thread_detail(
                    axum::extract::State(state.clone()),
                    axum::extract::Query(query),
                    crate::error::Path(child),
                ),
            )
            .await;
        if text == "amber" {
            assert!(focused.is_err());
        } else {
            let body = focused.unwrap().into_body();
            let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            let detail: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let preview = detail["branch"]["branched_from_preview"].as_str().unwrap();
            assert!(preview.starts_with("xxx") && !preview.contains("amber"));
            assert!(detail.to_string().contains("parcel"));
            assert!(!detail.to_string().contains("amber"));
        }
        store.registered_secret_values().replace(vec![]);
        let request = json!({"operation":"get_thread","path":{"id":child},"view":{"find":text}});
        let result = crate::handlers::conversations::REGISTER_DURING_READ
            .scope("amber-ending".into(), tool.execute(request, &context))
            .await;
        let answer = result.unwrap();
        let found = answer["matches"].as_array().unwrap().len();
        assert_eq!(found, usize::from(text == "parcel"), "{answer}");
        assert!(!answer.to_string().contains("amber-ending"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn search_resumes_after_newer_messages_arrive() {
    use swage_core::Role;
    use swage_storage::fixtures::{append_message, new_session};

    let (state, caller) = super::super::tests::sqlite_state_with_session().await;
    let context = context(&state, caller);
    let tool = resource_tool("conversation");
    let store = &state.storage;
    let general = state.topic_store.general_scope().await.unwrap();
    let session = store
        .create_conversation_session(new_session(general.id), None)
        .await
        .unwrap();
    let thread = store.list_by_session(session.id).await.unwrap()[0].id;
    for i in 0..15 {
        let message = store
            .append_message(append_message(thread, Role::User, format!("parcel {i}")))
            .await
            .unwrap();
        if i == 14 {
            let branch = store
                .create_branch_beside(thread, message.id, true, None, None)
                .await
                .unwrap();
            let repeated = store
                .append_message(append_message(
                    branch.child_thread_id,
                    Role::User,
                    "parcel 14",
                ))
                .await
                .unwrap();
            store
                .create_branch_beside(branch.child_thread_id, repeated.id, false, None, None)
                .await
                .unwrap();
        }
    }
    let search = json!({"operation":"search_conversations","query":{"text":"parcel"}});
    let first = tool.execute(search, &context).await.unwrap();
    let mut next = first["follow_up"]["arguments"].clone();
    assert!(next["query"]["cursor"].is_string());
    store
        .append_message(append_message(thread, Role::User, "parcel arriving later"))
        .await
        .unwrap();
    let given = next["query"]["cursor"].clone();
    let second = tool.execute(next.clone(), &context).await.unwrap();
    assert!(second.get("follow_up").is_none());
    let excerpts: Vec<_> = [&first, &second]
        .into_iter()
        .flat_map(|page| page["matches"].as_array().unwrap())
        .map(|hit| hit["excerpt"].as_str().unwrap())
        .collect();
    assert_eq!(
        excerpts,
        std::iter::once(14)
            .chain((0..15).rev())
            .map(|i| format!("parcel {i}"))
            .collect::<Vec<_>>()
    );
    for invalid in [
        json!("bad cursor"),
        serde_json::from_str(given.as_str().unwrap()).unwrap(),
        json!({"page":2}),
    ] {
        next["query"]["cursor"] = invalid;
        assert!(tool.execute(next.clone(), &context).await.is_err());
    }
    next["query"]["cursor"] = json!(null);
    assert!(tool.execute(next, &context).await.is_ok());
    assert!(
        tool.execute(
            json!({"operation":"search_conversations","query":{"text":"  "}}),
            &context
        )
        .await
        .is_err()
    );
}

/// The name of a field stands in every result of a tool. It neither counts
/// as something the tool returned nor hides what it did return.
#[tokio::test(flavor = "multi_thread")]
async fn search_quotes_what_a_tool_returned_and_not_the_names_of_its_fields() {
    use swage_core::Role;
    use swage_storage::{
        NewToolCall, NewTurn, TurnState,
        fixtures::{append_message, new_session},
    };

    let (state, caller) = super::super::tests::sqlite_state_with_session().await;
    let context = context(&state, caller);
    let tool = resource_tool("conversation");
    let store = &state.storage;
    let general = state.topic_store.general_scope().await.unwrap();
    let session = store
        .create_conversation_session(new_session(general.id), None)
        .await
        .unwrap();
    let thread = store.list_by_session(session.id).await.unwrap()[0].id;
    store
        .append_message(append_message(
            thread,
            Role::Assistant,
            "The migration was a success on Tuesday.",
        ))
        .await
        .unwrap();
    let turn = store
        .create_turn(NewTurn {
            thread_id: thread,
            agent_id: session.agent_id.clone(),
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let mut results = vec![
        json!({"stdout":"","success":false,
               "traceback":"Traceback (most recent call last):\n  File x\nValueError: bad row 41"}),
        json!({"output":"The report says output fell in March"}),
        json!({"item":"brass lamp","order":48213,"sent":null}),
        json!({"sizes":{"src/lantern.rs":912}}),
        json!([{"item":"tin kettle"},{"item":"oak shelf"}]),
        json!("plain words from a kiln"),
    ];
    results.extend(
        (0..12).map(|n| json!({"stdout":format!("built {n}"),"exit_code":0,"success":true})),
    );
    for (position, result) in results.into_iter().enumerate() {
        store
            .create_tool_call(NewToolCall {
                turn_id: turn.id,
                agent_id: session.agent_id.clone(),
                call_id: format!("call-{position}"),
                tool: "shell".into(),
                arguments: "{}".into(),
                result: Some(result.to_string()),
                model_result: None,
                execution: None,
                status: Some("success".into()),
                duration_ms: None,
                truncated: false,
                total_bytes: None,
                provider_round: 0,
                position: position as i32,
                parent_call_id: None,
                display_summary: None,
            })
            .await
            .unwrap();
    }
    let mut reply = append_message(thread, Role::Assistant, "Done.");
    reply.turn_id = Some(turn.id);
    store.append_message(reply).await.unwrap();

    for (text, quoted) in [
        ("success", &["The migration was a success on Tuesday."][..]),
        ("traceback", &["ValueError: bad row 41"]),
        ("output", &["The report says output fell in March"]),
        ("48213", &["brass lamp"]),
        ("lantern", &["src/lantern.rs: 912"]),
        ("kettle", &["oak shelf"]),
        ("kiln", &["plain words from a kiln"]),
        ("exit_code", &[]),
        ("stdout", &[]),
        ("true", &[]),
        ("null", &[]),
    ] {
        let page = tool
            .execute(
                json!({"operation":"search_conversations","query":{"text":text}}),
                &context,
            )
            .await
            .unwrap();
        let excerpts: Vec<_> = page["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["excerpt"].as_str().unwrap())
            .collect();
        assert_eq!(excerpts.len(), quoted.len(), "{text}: {excerpts:?}");
        for (excerpt, words) in excerpts.iter().zip(quoted) {
            assert!(excerpt.contains(words), "{text}: {excerpt}");
        }
    }
}

/// A search that has to read a whole store of 500 MB, in made-up words: 2000
/// short conversations and one of 1500 turns, the oldest and the longest
/// holding a rare word each and all of them a value registered since. Timed by hand on an optimised build, with the store's
/// directory in `SWAGE_SEARCH_STORE` so that a second run finds it built.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds a 500 MB store and times searches of it"]
async fn how_long_searches_of_a_large_store_take() {
    use rusqlite::params;
    use std::{fmt::Write as _, sync::Arc, time::Instant};

    let directory = std::path::PathBuf::from(
        std::env::var_os("SWAGE_SEARCH_STORE").expect("SWAGE_SEARCH_STORE names a directory"),
    );
    let path = directory.join("swage.db");
    let built = path.exists();
    let storage = Arc::new(swage_storage::SqliteStorage::open(&path).unwrap());
    if !built {
        let mut seed = 7_u64;
        let mut words = |count: usize| {
            let mut text = String::new();
            for index in 0..count {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                let word = (seed >> 33) % 4096;
                let end = if index % 12 == 11 { '\n' } else { ' ' };
                for place in [0, 4, 8] {
                    let syllables = b"babekilomunapisoratuvezo";
                    let from = ((word >> place) % 12 * 2) as usize;
                    text.push_str(std::str::from_utf8(&syllables[from..from + 2]).unwrap());
                }
                write!(text, "{end}").unwrap();
            }
            text
        };
        let topic = swage_storage::store::TopicStore::general_scope(storage.as_ref())
            .await
            .unwrap()
            .id
            .to_string();
        storage
            .with_conn(|conn| {
                let write = conn.unchecked_transaction()?;
                for conversation in 0..2001 {
                    let id = |kind: u128, index: u128| {
                        uuid::Uuid::from_u128(kind << 96 | conversation << 64 | index).to_string()
                    };
                    let at = (chrono::DateTime::UNIX_EPOCH
                        + chrono::Duration::hours(conversation as i64))
                    .to_rfc3339();
                    let (session, thread) = (id(1, 0), id(2, 0));
                    write.execute(
                        "INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at)
                         VALUES (?1, ?2, 'assistant', ?3, ?3)",
                        params![session, topic, at],
                    )?;
                    write.execute(
                        "INSERT INTO threads (id, session_id, agent_id, created_at, updated_at)
                         VALUES (?1, ?2, 'assistant', ?3, ?3)",
                        params![thread, session, at],
                    )?;
                    let turns = if conversation == 1000 { 1500 } else { 3 };
                    for index in 0..turns {
                        let turn = id(3, index);
                        write.execute(
                            "INSERT INTO turns (id, thread_id, agent_id, state, created_at)
                             VALUES (?1, ?2, 'assistant', 'completed', ?3)",
                            params![turn, thread, at],
                        )?;
                        for call in 0..4 {
                            let mut said = words(1000);
                            if (conversation, index, call) == (0, 0, 0) {
                                said.push_str("quillwort");
                            }
                            if (conversation, index, call) == (1000, 0, 0) {
                                said.push_str("foxglove");
                            }
                            if (index, call) == (0, 1) {
                                said.push_str("made-up-stored-value-3");
                            }
                            let result = json!({"content": said, "exit_code": 0}).to_string();
                            write.execute(
                                "INSERT INTO tool_calls (id, turn_id, call_id, tool, arguments,
                                     agent_id, result, model_result, status, position, created_at)
                                 VALUES (?1, ?2, ?1, 'shell', '{}', 'assistant', ?3, ?3,
                                         'success', ?4, ?5)",
                                params![id(4, index * 4 + call), turn, result, call as i64, at],
                            )?;
                        }
                        for (place, role, length) in [(0, "user", 40), (1, "assistant", 300)] {
                            write.execute(
                                "INSERT INTO messages (id, thread_id, turn_id, role, origin,
                                     content, position, agent_id, created_at)
                                 VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, 'assistant', ?7)",
                                params![
                                    id(5, index * 2 + place),
                                    thread,
                                    turn,
                                    role,
                                    words(length),
                                    (index * 2 + place) as i64,
                                    at
                                ],
                            )?;
                        }
                    }
                }
                write.commit()
            })
            .await
            .unwrap();
    }
    println!("{} MB", std::fs::metadata(&path).unwrap().len() / 1_000_000);

    let general = swage_storage::store::TopicStore::general_scope(storage.as_ref())
        .await
        .unwrap();
    let caller = swage_storage::store::SessionStore::create_session(
        storage.as_ref(),
        swage_storage::fixtures::new_session(general.id),
    )
    .await
    .unwrap();
    let state = crate::state::AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
        storage as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    state.storage.registered_secret_values().replace(
        (0..10)
            .map(|n| format!("made-up-stored-value-{n}"))
            .collect(),
    );
    let context = context(&state, caller.id);
    let tool = resource_tool("conversation");
    for (text, matches) in [
        ("quillwort", 1),
        ("QUILLWORT", 1),
        ("foxglove", 1),
        ("snapdragon", 0),
        ("exit_code\": 1", 0),
        // A field of every result, so each document is read and none holds it.
        ("exit_code", 0),
        ("stored-value", 0),
        ("zq", 0),
        ("bakilo", 12),
    ] {
        for _ in 0..3 {
            let started = Instant::now();
            let page = tool
                .execute(
                    json!({"operation":"search_conversations","query":{"text":text}}),
                    &context,
                )
                .await
                .unwrap();
            println!("{text:>16}: {:?}", started.elapsed());
            assert_eq!(page["matches"].as_array().unwrap().len(), matches);
        }
    }
}

/// One busy reply with repeated provider ids. The relevant report is near the end.
async fn busy_thread(
    state: &crate::state::AppState,
) -> (uuid::Uuid, uuid::Uuid, uuid::Uuid, uuid::Uuid) {
    use swage_core::Role;
    use swage_storage::{
        NewToolCall, NewTurn, TurnState,
        fixtures::{append_message, new_session},
    };
    let store = &state.storage;
    let topic = state.topic_store.general_scope().await.unwrap();
    let session = store
        .create_conversation_session(new_session(topic.id), None)
        .await
        .unwrap();
    let thread = store.list_by_session(session.id).await.unwrap()[0].id;
    for i in 0..13 {
        store
            .append_message(append_message(
                thread,
                Role::User,
                format!("Check warehouse {i}."),
            ))
            .await
            .unwrap();
        store
            .append_message(append_message(
                thread,
                Role::Assistant,
                "Checked stock levels.",
            ))
            .await
            .unwrap();
    }
    let turn = store
        .create_turn(NewTurn {
            thread_id: thread,
            agent_id: session.agent_id.clone(),
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    for i in 0..50 {
        let line = if i == 48 {
            format!(
                "{}The Juniper shipment left from quay 74. {}🔩private-sample-value{}fin",
                "Containers inspected. ".repeat(120),
                "é".repeat(220),
                "螺".repeat(600)
            )
        } else {
            format!(
                "Warehouse {i} report. {}",
                "Stored in section D. ".repeat(24)
            )
        };
        store
            .create_tool_call(NewToolCall {
                turn_id: turn.id,
                agent_id: session.agent_id.clone(),
                call_id: format!("lookup-{}", i % 3),
                tool: "lookup".into(),
                arguments: json!({"warehouse":i}).to_string(),
                result: Some(json!({"report":line}).to_string()),
                model_result: None,
                execution: None,
                status: Some("success".into()),
                duration_ms: None,
                truncated: false,
                total_bytes: None,
                provider_round: i,
                position: i,
                parent_call_id: None,
                display_summary: None,
            })
            .await
            .unwrap();
    }
    let mut reply = append_message(
        thread,
        Role::Assistant,
        "All fifty warehouse reports checked.",
    );
    reply.turn_id = Some(turn.id);
    let reply = store.append_message(reply).await.unwrap();
    store
        .update_response(turn.id, &"long reply private-sample-value ".repeat(420))
        .await
        .unwrap();
    store
        .update_turn_state(turn.id, TurnState::Completed)
        .await
        .unwrap();
    store
        .registered_secret_values()
        .replace(vec!["private-sample-value".into()]);
    (session.id, thread, reply.id, turn.id)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reader_can_find_one_call_and_read_past_the_match_without_replaying_the_thread() {
    use swage_core::Role;
    use swage_storage::fixtures::append_message;
    let (state, caller) = super::super::tests::sqlite_state_with_session().await;
    let (session, thread, reply, turn) = busy_thread(&state).await;
    let tool = resource_tool("conversation");
    let ctx = context(&state, caller);
    let read = async |args: serde_json::Value| {
        swage_tool::validation::validate_tool_schema(tool.name(), &tool.parameters(), &args)
            .unwrap();
        let page = tool.execute(args, &ctx).await.unwrap();
        assert!(!page.to_string().contains("private-sample"));
        page
    };
    let request = json!({"operation":"get_thread","path":{"id":thread}});
    let own = tool
        .execute(request.clone(), &context(&state, session))
        .await
        .unwrap();
    assert!(!own.to_string().contains("Check warehouse"));
    let mut page = read(json!({
        "operation":"get_conversation","path":{"id":session},"view":{"max_output_bytes":1024}
    }))
    .await;
    assert_eq!(page["message_count"], 27);
    let mut ids = Vec::new();
    loop {
        assert!(!page.to_string().contains("Containers inspected"));
        let messages = page["messages"].as_array().unwrap();
        ids.extend(messages.iter().map(|m| m["id"].clone()));
        let Some(next) = page["follow_up"].get("arguments") else {
            assert_eq!(messages.last().unwrap()["tools"]["lookup"], 50);
            break;
        };
        page = read(next.clone()).await;
    }
    assert_eq!(ids.len(), 27);
    assert_eq!(ids.last(), Some(&json!(reply)));
    let words =
        read(json!({"operation":"search_conversations","query":{"text":"warehouse 12."}})).await;
    let found = read(words["matches"][0]["open"]["arguments"].clone()).await;
    assert!(found["content"].as_str().unwrap().contains("warehouse 12."));
    // Four of the first twelve hits share a provider id. Each link has
    // to reach its own report even when all four contain the search text.
    let many = read(json!({"operation":"search_conversations","query":{"text":"section D"}})).await;
    let first = read(many["matches"][0]["open"]["arguments"].clone()).await;
    assert_eq!(first["call"]["number"], 1);
    let search = read(json!({"operation":"search_conversations","query":{"text":"Juniper"}})).await;
    let mut next = search["matches"][0]["open"]["arguments"].clone();
    next["view"]["max_output_bytes"] = json!(850);
    let mut page = read(next.clone()).await;
    assert!(page.to_string().contains("quay 74"));
    let continuation = page["follow_up"]["arguments"].clone();
    let mut output = String::new();
    let frame = swage_core::DeliveredMaterialFrame::authored();
    for _ in 0..12 {
        if let Some(part) = page["result"].as_str() {
            let part = part
                .strip_prefix(&format!("{}\n\n", frame.opening))
                .unwrap()
                .strip_suffix(&format!("\n\n{}", frame.closing))
                .unwrap();
            assert!(part.len() <= 850);
            output.push_str(part);
        }
        let Some(next) = page["follow_up"].get("arguments") else {
            break;
        };
        page = read(next.clone()).await;
    }
    assert!(output.contains("quay 74") && output.ends_with("fin"));
    let single = read(json!({
        "operation":"get_thread","path":{"id":thread},"view":{"message_id":reply,"call":49}
    }))
    .await;
    assert_eq!(single["call"]["number"], 49);
    assert_eq!(single["call"]["arguments"]["warehouse"], 48);
    assert!(single.to_string().contains("Containers inspected"));
    assert!(!single.to_string().contains("section D"));
    let turned = resource_tool("conversation_turn")
        .execute(
            json!({"operation":"get_turn","path":{"id":turn},"view":{"max_output_bytes":300}}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(turned["follow_up"].is_object());
    assert!(!turned.to_string().contains("private-sample"));
    let mut branch_read = read(
        json!({"operation":"get_thread","path":{"id":thread},"view":{"max_output_bytes":1024}}),
    )
    .await["follow_up"]["arguments"]
        .clone();
    let branch = state
        .storage
        .create_branch_beside(thread, reply, false, None, None)
        .await
        .unwrap();
    branch_read["path"]["id"] = json!(branch.child_thread_id);
    assert_eq!(read(branch_read).await["changed"], true);
    state
        .storage
        .append_message(append_message(thread, Role::User, "Revised the request"))
        .await
        .unwrap();
    // What was said since is no reason to begin the report again.
    let on = read(continuation.clone()).await;
    assert!(on["result"].is_string(), "{on}");
    let mut elsewhere = continuation;
    elsewhere["view"]["call"] = json!(1);
    elsewhere["view"].as_object_mut().unwrap().remove("find");
    let stale = read(elsewhere).await;
    assert_eq!(stale["changed"], true);
    assert!(stale.get("result").is_none());
    let again = read(stale["follow_up"]["arguments"].clone()).await;
    assert_eq!(again["call"]["number"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_search_of_one_thread_reaches_what_its_outline_leaves_out() {
    let (state, caller) = super::super::tests::sqlite_state_with_session().await;
    let (_, thread, reply, _) = busy_thread(&state).await;
    let tool = resource_tool("conversation");
    let ctx = context(&state, caller);
    let read = async |view: serde_json::Value| {
        tool.execute(
            json!({"operation":"get_thread","path":{"id":thread},"view":view}),
            &ctx,
        )
        .await
        .unwrap()
    };
    let outline = tool
        .execute(json!({"operation":"get_thread","path":{"id":thread}}), &ctx)
        .await
        .unwrap();
    assert!(!outline.to_string().contains("Juniper"));
    // Fifty results are left out, and the answer itself says so.
    assert!(outline["note"].as_str().unwrap().contains("50"));
    let speech = read(json!({"detail":"speech"})).await;
    assert!(speech["note"].as_str().unwrap().contains("50"));
    let message = read(json!({"message_id":reply})).await;
    assert_eq!(message["message"]["call_results_omitted"], true);

    let found = read(json!({"find":"juniper"})).await;
    let hits = found["matches"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["message_id"], json!(reply));
    assert_eq!(hits[0]["call"], 49);
    let opened = tool
        .execute(hits[0]["open"]["arguments"].clone(), &ctx)
        .await
        .unwrap();
    assert!(opened["result"].as_str().unwrap().contains("quay 74"));

    // Words that stand apart, as somebody asking would put them.
    let apart = read(json!({"find":"quay: Juniper?"})).await;
    let hits = apart["matches"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert!(apart["note"].is_string());
    let opened = tool
        .execute(hits[0]["open"]["arguments"].clone(), &ctx)
        .await
        .unwrap();
    assert!(opened["result"].as_str().unwrap().contains("quay 74"));

    let nothing = read(json!({"find":"Rosemary"})).await;
    assert_eq!(nothing["matches"], json!([]));
    assert!(nothing["note"].is_string());
    for mistaken in [
        json!({"call":3}),
        json!({"stretch":1}),
        json!({"find":"quay","detail":"speech"}),
        json!({"message_id":uuid::Uuid::new_v4()}),
        json!({"message_id":reply,"call":51}),
        json!({"cursor":"page two"}),
    ] {
        let error = tool
            .execute(
                json!({"operation":"get_thread","path":{"id":thread},"view":mistaken}),
                &ctx,
            )
            .await
            .unwrap_err();
        let error = error.to_string();
        assert!(error.starts_with("invalid parameters"), "{error}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_that_fits_is_given_whole_with_the_results_of_its_calls() {
    use swage_storage::{NewToolCall, NewTurn, TurnState, fixtures::append_message};
    let (state, caller) = super::super::tests::sqlite_state_with_session().await;
    let session = super::super::tests::started_conversation(&state, caller).await;
    let store = &state.storage;
    let thread = store.list_by_session(session).await.unwrap()[0].id;
    store
        .append_message(append_message(
            thread,
            swage_core::Role::User,
            "Which quay?",
        ))
        .await
        .unwrap();
    let turn = store
        .create_turn(NewTurn {
            thread_id: thread,
            agent_id: "gateway".into(),
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    store
        .create_tool_call(NewToolCall {
            turn_id: turn.id,
            agent_id: "gateway".into(),
            call_id: "a".into(),
            tool: "lookup".into(),
            arguments: json!({"ship":"Juniper"}).to_string(),
            result: Some(json!("Quay 74").to_string()),
            model_result: None,
            execution: None,
            status: Some("success".into()),
            duration_ms: None,
            truncated: false,
            total_bytes: None,
            provider_round: 0,
            position: 0,
            parent_call_id: None,
            display_summary: None,
        })
        .await
        .unwrap();
    let mut reply = append_message(thread, swage_core::Role::Assistant, "Found it.");
    reply.turn_id = Some(turn.id);
    store.append_message(reply).await.unwrap();
    let tool = resource_tool("conversation");
    let request = json!({"operation":"get_conversation","path":{"id":session}});
    let whole = tool
        .execute(request.clone(), &context(&state, caller))
        .await
        .unwrap();
    let messages = whole["messages"].as_array().unwrap();
    assert_eq!(messages[0]["content"], "Which quay?");
    assert_eq!(messages[1]["content"], "Found it.");
    let call = &messages[1]["parts"][0]["call"];
    assert_eq!(call["arguments"]["ship"], "Juniper");
    assert!(call["result"].as_str().unwrap().contains("Quay 74"));
    assert!(whole.get("follow_up").is_none());
    // A smaller answer asked for is an outline, which says what it omits.
    let mut small = request.clone();
    small["view"] = json!({"max_output_bytes":400});
    let small = tool.execute(small, &context(&state, caller)).await.unwrap();
    assert!(!small.to_string().contains("Quay 74"));
    // The agent working in it has all of that before it.
    let own = tool
        .execute(request, &context(&state, session))
        .await
        .unwrap();
    assert_eq!(own["own_conversation"], true);
    assert!(!own.to_string().contains("Found it."));
}

/// Long work the model was given notes of twice: the opening talk, then the
/// first two rounds of a turn whose third is still in the conversation.
#[tokio::test(flavor = "multi_thread")]
async fn a_compacted_conversation_opens_with_its_account_and_leads_to_what_is_behind_it() {
    use swage_core::Role;
    use swage_storage::{
        NewToolCall, NewTurn, TurnState, fixtures::append_message, model::ConversationStretch,
    };
    let (state, caller) = super::super::tests::sqlite_state_with_session().await;
    let session = super::super::tests::started_conversation(&state, caller).await;
    let store = &state.storage;
    let thread = store.list_by_session(session).await.unwrap()[0].id;
    let mut early = Vec::new();
    for (role, text) in [
        (
            Role::User,
            format!("Use oak, no glue. {}", "board ".repeat(900)),
        ),
        (
            Role::Assistant,
            format!("Bin 17 has the offcuts. {}", "plank ".repeat(900)),
        ),
    ] {
        let row = store
            .append_message(append_message(thread, role, text))
            .await
            .unwrap();
        early.push(row.id);
    }
    let turn = store
        .create_turn(NewTurn {
            thread_id: thread,
            agent_id: "gateway".into(),
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let mut ask = append_message(thread, Role::User, "Turn the legs.");
    ask.turn_id = Some(turn.id);
    let ask = store.append_message(ask).await.unwrap();
    let mut calls = Vec::new();
    for round in 0..3 {
        let call = store
            .create_tool_call(NewToolCall {
                turn_id: turn.id,
                agent_id: "gateway".into(),
                call_id: "lathe".into(),
                tool: "lathe".into(),
                arguments: json!({"leg":round}).to_string(),
                result: Some(json!(format!("Leg {round} measures 4{round} mm")).to_string()),
                model_result: None,
                execution: None,
                status: Some("success".into()),
                duration_ms: None,
                truncated: false,
                total_bytes: None,
                provider_round: round,
                position: round,
                parent_call_id: None,
                display_summary: None,
            })
            .await
            .unwrap();
        calls.push(call.id);
    }
    let mut reply = append_message(thread, Role::Assistant, "Three legs are done.");
    reply.turn_id = Some(turn.id);
    let reply = store.append_message(reply).await.unwrap();
    let save = async |sequence: usize, covered: Vec<uuid::Uuid>, account: Option<&str>| {
        store
            .save_stretch(ConversationStretch {
                thread_id: thread,
                sequence,
                turn_id: turn.id,
                round: sequence,
                covered,
                follows: None,
                verbatim: false,
                summary: format!("Notes on part {sequence}."),
                account: account.map(str::to_owned),
                reason: "Full".into(),
            })
            .await
            .unwrap();
    };
    let tool = resource_tool("conversation");
    let read = async |args: serde_json::Value, reader| {
        tool.execute(args, &context(&state, reader)).await.unwrap()
    };
    let first = json!({"operation":"get_conversation","path":{"id":session}});
    let view = |view: serde_json::Value| json!({"operation":"get_thread","path":{"id":thread},"view":view});

    save(1, early.clone(), None).await;
    let once = read(first.clone(), caller).await;
    assert_eq!(once["summary"], "Notes on part 1.");
    assert!(once.get("account").is_none());

    save(2, calls[..2].to_vec(), Some("Oak legs, no glue.")).await;
    let page = read(first.clone(), caller).await;
    assert_eq!(page["account"], "Oak legs, no glue.");
    assert!(page.get("summary").is_none());
    let stretches = page["stretches"].as_array().unwrap();
    assert_eq!(stretches.len(), 2);
    assert_eq!(stretches[0]["first"]["id"], json!(early[0]));
    assert_eq!(stretches[0]["last"]["id"], json!(early[1]));
    assert_eq!(stretches[1]["first"]["id"], json!(reply.id));
    let since: Vec<_> = page["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["id"].clone())
        .collect();
    assert_eq!(since, [json!(ask.id), json!(reply.id)]);

    let notes = read(view(json!({"stretch":1})), caller).await;
    assert_eq!(notes["summary"], "Notes on part 1.");
    let behind = read(view(json!({"stretch":1,"detail":"outline"})), caller).await;
    assert_eq!(behind["messages"].as_array().unwrap().len(), 2);
    let found = read(view(json!({"find":"bin 17"})), caller).await;
    assert_eq!(found["matches"][0]["message_id"], json!(early[1]));

    // The agent working there has the account and the latest messages.
    // What it no longer has is a call away, its own turn's work included.
    let own = read(first, session).await;
    for held in ["Oak legs", "Notes on part", "Turn the legs."] {
        assert!(!own.to_string().contains(held), "{own}");
    }
    assert_eq!(own["stretches"], page["stretches"]);
    let measured = read(view(json!({"find":"leg 1 measures"})), session).await;
    assert_eq!(measured["matches"][0]["call"], 2);

    // It has lost what the notes stand for, so an outline that reaches
    // behind them shows the text, and says what an outline leaves out.
    for reached in [
        json!({"stretch":1,"detail":"outline"}),
        json!({"detail":"outline"}),
        json!({"message_id":early[0],"detail":"outline"}),
    ] {
        let theirs = read(view(reached.clone()), caller).await;
        let own = read(view(reached), session).await;
        assert_eq!(own["own_conversation"], true);
        assert_eq!(own["note"], theirs["note"]);
        assert_eq!(own["messages"], theirs["messages"]);
        assert!(own.to_string().contains("Use oak, no glue."), "{own}");
    }
    let since = read(
        view(json!({"message_id":ask.id,"detail":"outline"})),
        session,
    )
    .await;
    assert!(!since.to_string().contains("Turn the legs."));
    assert_eq!(since["note"], own["note"]);

    // The turn whose first calls the notes took in is not told that it
    // still has them all.
    let in_turn = async |args| {
        let mut base = swage_tool::context::MockToolContext::new("gateway", session.to_string());
        base.turn_id = Some(turn.id);
        let ctx = crate::tool_executor::GatewayToolContext::new(
            &base,
            tokio::sync::mpsc::unbounded_channel().0,
            state.storage.clone(),
        )
        .with_app_state(Some(state.clone()));
        tool.execute(args, &ctx).await.unwrap()
    };
    let first = json!({"operation":"get_conversation","path":{"id":session}});
    let cut = json!({"messages_removed":4});
    let report = |cuts: usize| json!({"compaction_applied":vec![cut.clone(); cuts]}).to_string();
    store.store_snapshot(turn.id, &report(2)).await.unwrap();
    let working = in_turn(first.clone()).await;
    assert!(!working.to_string().contains("Oak legs"));
    assert_ne!(working["note"], own["note"]);

    // A third cut saved no stretch, so what it took can't be told from
    // what the agent still has. It is given all of it.
    store.store_snapshot(turn.id, &report(3)).await.unwrap();
    let lost = in_turn(first).await;
    assert_eq!(lost["account"], "Oak legs, no glue.");
    assert_eq!(lost["note"], page["note"]);
    assert_eq!(lost["messages"][0]["content"], "Turn the legs.");
}

/// History can leave an agent's view with nothing kept in its place. Its own
/// conversation is then read as any other is.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_lost_its_history_is_given_the_text_again() {
    use swage_storage::{NewTurn, TurnState, fixtures::append_message};
    let (state, caller) = super::super::tests::sqlite_state_with_session().await;
    let tool = resource_tool("conversation");
    let store = &state.storage;
    let cases = [
        (
            "kept",
            json!({"compaction_applied":[{"messages_removed":0}]}),
        ),
        (
            "budget",
            json!({"compaction_applied":[{"messages_removed":2}]}),
        ),
        (
            "script",
            json!({"declared_omissions":[{"element":"history","reason":"new task"}]}),
        ),
        ("program", json!({})),
    ];
    for (case, report) in cases {
        let session = super::super::tests::started_conversation(&state, caller).await;
        let thread = store.list_by_session(session).await.unwrap()[0].id;
        store
            .append_message(append_message(
                thread,
                swage_core::Role::User,
                "The gate code is on the fridge.",
            ))
            .await
            .unwrap();
        let turn = store
            .create_turn(NewTurn {
                thread_id: thread,
                agent_id: "gateway".into(),
                state: TurnState::Processing,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        store
            .store_snapshot(turn.id, &report.to_string())
            .await
            .unwrap();
        if case == "program" {
            crate::model_calls::record_installed_program_turn(
                &state,
                session,
                turn.id,
                "Codex",
                "codex-plan",
            )
            .await;
        }
        let mut base = swage_tool::context::MockToolContext::new("gateway", session.to_string());
        base.turn_id = Some(turn.id);
        let ctx = crate::tool_executor::GatewayToolContext::new(
            &base,
            tokio::sync::mpsc::unbounded_channel().0,
            state.storage.clone(),
        )
        .with_app_state(Some(state.clone()));
        for view in [json!({}), json!({"detail":"outline"})] {
            let read = tool
                .execute(
                    json!({"operation":"get_thread","path":{"id":thread},"view":view}),
                    &ctx,
                )
                .await
                .unwrap();
            assert_eq!(read["own_conversation"], true);
            assert_eq!(
                read.to_string().contains("fridge"),
                case != "kept",
                "{case}: {read}"
            );
        }
    }
}

/// A long request read to be sent again is the person's, on every part.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_request_reads_as_what_the_person_wrote() {
    use swage_storage::fixtures::append_message;
    let (state, caller) = super::super::tests::sqlite_state_with_session().await;
    let session = super::super::tests::started_conversation(&state, caller).await;
    let store = &state.storage;
    let thread = store.list_by_session(session).await.unwrap()[0].id;
    let text = "\"Zoë\" asked\nfor this. ".repeat(900);
    let row = store
        .append_message(append_message(
            thread,
            swage_core::Role::User,
            text.as_str(),
        ))
        .await
        .unwrap();
    let tool = resource_tool("conversation");
    let ctx = context(&state, caller);
    let mut args = json!({"operation":"get_thread","path":{"id":thread},
        "view":{"message_id":row.id}});
    let mut read = String::new();
    for _ in 0..6 {
        let page = tool.execute(args, &ctx).await.unwrap();
        read.push_str(page["content"].as_str().unwrap_or_default());
        let Some(next) = page["follow_up"].get("arguments") else {
            break;
        };
        args = next.clone();
    }
    assert_eq!(read, text);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delivery_keeps_its_frame_on_the_outline_search_and_speech_reads() {
    use swage_storage::{MessageOrigin, NewQueuedTurnInput, fixtures::append_message};
    let (state, caller) = super::super::tests::sqlite_state_with_session().await;
    let session = super::super::tests::started_conversation(&state, caller).await;
    let thread = state.storage.list_by_session(session).await.unwrap()[0].id;
    let mut delivery = append_message(thread, swage_core::Role::User, "Packing slip 802");
    delivery.origin = MessageOrigin::Delegation;
    delivery.delivered = true;
    state.storage.append_message(delivery).await.unwrap();
    state
        .storage
        .enqueue_turn_input(NewQueuedTurnInput {
            session_id: session,
            thread_id: thread,
            client_id: None,
            content: "Wait for my call".into(),
            origin: MessageOrigin::User,
            attended: true,
            own_turn: false,
            delivery_targets: vec![],
            requested_model: None,
            turn_options: None,
            skill_names: vec![],
            attachments: vec![],
            schedule_run_id: None,
            channel_message_ids: vec![],
            limits_handed_on: None,
        })
        .await
        .unwrap();

    let ctx = context(&state, caller);
    let tool = resource_tool("conversation");
    let read = async |args| tool.execute(args, &ctx).await.unwrap();
    let outline = read(json!({"operation":"get_conversation","path":{"id":session}})).await;
    let speech =
        read(json!({"operation":"get_thread","path":{"id":thread},"view":{"detail":"speech"}}))
            .await;
    let search =
        read(json!({"operation":"search_conversations","query":{"text":"slip 802"}})).await;
    let frame = swage_core::DeliveredMaterialFrame::authored();
    for text in [
        &outline["messages"][0]["content"],
        &speech["messages"][0]["content"],
        &search["matches"][0]["excerpt"],
    ] {
        assert_eq!(text.as_str().unwrap(), frame.wrap("Packing slip 802"));
    }
    assert_eq!(outline["queued_count"], 1);
    assert!(!outline.to_string().contains("Wait for my call"));
    let waiting =
        read(json!({"operation":"get_thread","path":{"id":thread},"view":{"detail":"queued"}}))
            .await;
    assert_eq!(waiting["queued"][0]["content"], "Wait for my call");
    assert!(waiting.get("messages").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn recording_a_read_does_not_move_the_reader_of_their_own_thread() {
    use swage_storage::NewToolCall;
    use swage_tool::context::MockToolContext;
    let (state, _) = super::super::tests::sqlite_state_with_session().await;
    let (session, thread, _, turn) = busy_thread(&state).await;
    let mut base = MockToolContext::new("gateway", session.to_string());
    base.turn_id = Some(turn);
    let ctx = crate::tool_executor::GatewayToolContext::new(
        &base,
        tokio::sync::mpsc::unbounded_channel().0,
        state.storage.clone(),
    )
    .with_app_state(Some(state.clone()));
    let tool = resource_tool("conversation");
    let request = json!({
        "operation":"get_thread","path":{"id":thread},"view":{"max_output_bytes":1024}
    });
    let first = tool.execute(request.clone(), &ctx).await.unwrap();
    let count = first["messages"].as_array().unwrap().len();
    state
        .storage
        .create_tool_call(NewToolCall {
            turn_id: turn,
            agent_id: "gateway".into(),
            call_id: "read-1".into(),
            tool: "conversation".into(),
            arguments: request.to_string(),
            result: Some(first.to_string()),
            model_result: None,
            execution: None,
            status: Some("success".into()),
            duration_ms: None,
            truncated: false,
            total_bytes: None,
            provider_round: 51,
            position: 51,
            parent_call_id: None,
            display_summary: None,
        })
        .await
        .unwrap();
    let next = tool
        .execute(first["follow_up"]["arguments"].clone(), &ctx)
        .await
        .unwrap();
    assert_eq!(next["messages"][0]["position"], count);
    assert!(!next.to_string().contains("Check warehouse"));
}
