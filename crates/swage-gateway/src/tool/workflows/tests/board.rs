use super::*;

use swage_protocol::client::workflow::board::{BoardDirectory, BoardMember, BoardRole};
use swage_storage::{NewSession, SessionOrigin, fixtures};

/// A run the person started, with a writer and the person on its board.
async fn team(state: &AppState, topic: Uuid) -> (Uuid, Uuid) {
    let (run, workers) = team_of(state, topic, &["writer"]).await;
    (run, workers[0])
}

/// A run the person started, with the person and a worker at each address on
/// its board. Gives each worker's session, in the order named.
async fn team_of(state: &AppState, topic: Uuid, addresses: &[&str]) -> (Uuid, Vec<Uuid>) {
    team_with(state, topic, addresses, &[]).await
}

/// The same with a specialist at each of the further addresses.
async fn team_with(
    state: &AppState,
    topic: Uuid,
    addresses: &[&str],
    specialists: &[&str],
) -> (Uuid, Vec<Uuid>) {
    let run = state
        .storage
        .create_workflow_run(fixtures::new_workflow_run(topic))
        .await
        .unwrap();
    let run_id = run.id;
    let journal = async |seq: usize, kind: &str, request| {
        state
            .storage
            .create_workflow_journal_intent(swage_storage::NewWorkflowJournalIntent {
                run_id,
                seq: seq as u64,
                kind: kind.into(),
                args_hash: swage_workflow::journal_args_hash(&request),
                request,
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
            .unwrap()
            .id
    };
    let member = |address: &str, role| BoardMember {
        id: Uuid::new_v4(),
        role,
        address: address.into(),
        responsibility: address.into(),
        available: true,
        cannot_post: false,
    };
    let mut members = vec![member("operator", BoardRole::Operator)];
    members.extend(
        specialists
            .iter()
            .map(|at| member(at, BoardRole::Specialist)),
    );
    let mut sessions = Vec::new();
    for (index, address) in addresses.iter().enumerate() {
        let worker_id = journal(index * 2 + 1, "worker", json!({"action":"open"})).await;
        state
            .storage
            .complete_workflow_journal_entry(worker_id, json!({"worker_id":worker_id, "creation":{"tools":["workflow_board_read", "workflow_board_post"]}}))
            .await
            .unwrap();
        members.push(member(address, BoardRole::Worker { worker_id }));
        let call = journal(index * 2 + 2, "agent_call", json!({"worker": worker_id})).await;
        let session = state
            .storage
            .create_session(NewSession {
                origin: SessionOrigin::WorkflowWorker { run_id },
                metadata: Some(json!({"agent_call_scope": call})),
                ..fixtures::new_session(topic)
            })
            .await
            .unwrap();
        sessions.push(session.id);
    }
    let opening = journal(addresses.len() * 2 + 1, "board", json!({"action":"open"})).await;
    let directory = BoardDirectory {
        run_id,
        addressed_turns: Default::default(),
        members,
    };
    assert!(
        state
            .storage
            .open_workflow_board(opening, directory)
            .await
            .unwrap()
            .is_some()
    );
    (run_id, sessions)
}

/// The addresses a send reports its post went to.
fn sent_to(sent: &Value) -> Value {
    let recipients = sent["recipients"].as_array().unwrap();
    recipients.iter().map(|r| r["address"].clone()).collect()
}

fn open() -> Value {
    json!({"action":"discussion_open", "title":"Layout", "body":"Two columns?", "send_id":"layout"})
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_grant_only_reaches_the_board_that_admitted_the_session() {
    let (state, person) = sqlite_state_with_session().await;
    let topic = state
        .storage
        .get_session(person)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    let (run, writer) = team(&state, topic).await;
    let (other, colleague) = team(&state, topic).await;
    let names = [BoardUse::Read.name(), BoardUse::TakePart.name()];
    let outside = dispatcher(&names);
    assert!(outside.tool_definitions().is_empty());
    let read = json!({"view":"discussions"});
    let err = outside
        .dispatch(
            WORKFLOW_INSPECT,
            read.clone(),
            &context(&state, person, &outside),
            "gateway",
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::InvalidParameters { .. }));

    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(INSPECT.for_board_member()),
        Arc::new(CONTROL.for_board_member()),
    ];
    let d = Arc::new(ToolDispatcher::allow_all(tools));
    assert!(names.iter().all(|grant| d.offers_key(grant)));
    let ctx = context(&state, writer, &d);
    let call =
        async |tool: &str, p: Value| d.dispatch(tool, p, &ctx, "gateway").await.unwrap().result;
    let empty = call(WORKFLOW_INSPECT, read.clone()).await;
    assert_eq!(empty["run_id"], json!(run));
    assert_eq!(empty["reading_as"], "writer");
    assert_eq!(empty["latest_post_seq"], 0);
    let reader = dispatcher(&[BoardUse::Read.name()]);
    let reader_ctx = context(&state, writer, &reader);
    assert!(matches!(
        reader
            .dispatch(WORKFLOW_CONTROL, open(), &reader_ctx, "gateway")
            .await,
        Err(ToolError::PermissionDenied { .. })
    ));
    let opened = call(WORKFLOW_CONTROL, open()).await;
    assert_eq!(opened["following"], true);
    assert_eq!(sent_to(&opened), json!([]));
    let id = &opened["discussion_id"];
    let retry = call(WORKFLOW_CONTROL, open()).await;
    assert_eq!(retry["already_sent"], true);
    assert_eq!(&retry["post_id"], id);

    let original = call(WORKFLOW_INSPECT, json!({"view":"discussions","post_id":id})).await;
    assert_eq!(
        original,
        call(
            WORKFLOW_INSPECT,
            json!({
                "view":"discussions","post_id":id,"discussion_id":id,"run_id":run,
                "any_topic":true,"for_person":false,"worker_id":""
            })
        )
        .await
    );
    let other_ctx = context(&state, colleague, &d);
    for (name, args) in [
        (WORKFLOW_INSPECT, json!({"view":"discussions","run_id":run})),
        (
            WORKFLOW_INSPECT,
            json!({"view":"discussions","any_topic":true,"run_id":run}),
        ),
        (WORKFLOW_INSPECT, json!({"view":"discussions","post_id":id})),
        (
            WORKFLOW_INSPECT,
            json!({"view":"discussions","post_id":id,"discussion_id":id}),
        ),
        (
            WORKFLOW_CONTROL,
            json!({"action":"discussion_follow","discussion_id":id}),
        ),
        (
            WORKFLOW_CONTROL,
            json!({"action":"discussion_reply","discussion_id":id,"body":"OK","send_id":"answer"}),
        ),
    ] {
        assert!(d.dispatch(name, args, &other_ctx, "gateway").await.is_err());
    }
    assert!(
        state
            .storage
            .board_snapshot(other)
            .await
            .unwrap()
            .posts
            .is_empty()
    );
    for (name, args) in [
        (
            WORKFLOW_INSPECT,
            json!({"view":"discussions","topic_id":topic,"run_id":run}),
        ),
        (
            WORKFLOW_INSPECT,
            json!({"view":"discussions","post_id":id,"after_post_seq":0}),
        ),
        (
            WORKFLOW_CONTROL,
            json!({"action":"discussion_open","body":"Hi","title":"Idea"}),
        ),
        (
            WORKFLOW_CONTROL,
            json!({"action":"discussion_open","title":"Other","body":"B","send_id":"layout"}),
        ),
    ] {
        assert!(d.dispatch(name, args, &ctx, "gateway").await.is_err());
    }
    assert_eq!(call(WORKFLOW_INSPECT, read).await["latest_post_seq"], 1);
    let body = "a".repeat(20_000);
    let sent = call(
        WORKFLOW_CONTROL,
        json!({"action":"discussion_reply","discussion_id":id,"send_id":"long","body":body}),
    )
    .await;
    let page = call(
        WORKFLOW_INSPECT,
        json!({"view":"discussions","discussion_id":id}),
    )
    .await;
    let cursor = &page["next_after_post_seq"];
    assert_eq!(cursor, &opened["seq"]);
    let page = call(
        WORKFLOW_INSPECT,
        json!({"view":"discussions","discussion_id":id,"after_post_seq":cursor}),
    )
    .await;
    let mut page = page;
    let mut contents = String::new();
    loop {
        let fragment = page["output"].as_str().unwrap();
        assert!(fragment.len() < body.len());
        let frame = swage_core::DeliveredMaterialFrame::authored();
        contents.push_str(
            fragment
                .strip_prefix(&format!("{}\n\n", frame.opening))
                .unwrap()
                .strip_suffix(&format!("\n\n{}", frame.closing))
                .unwrap(),
        );
        let Some(next) = page["follow_up"].get("arguments") else {
            break;
        };
        page = call(WORKFLOW_INSPECT, next.clone()).await;
    }
    let read: Value = serde_json::from_str(&contents).unwrap();
    assert_eq!(read["body"], body);
    assert_eq!(read["post_id"], sent["post_id"]);
    assert!(page["next_after_post_seq"].is_null());

    // Exact retries still work when masking changes what the board kept.
    let first = "private-value-one";
    let second = "private-value-two";
    state
        .storage
        .registered_secret_values()
        .replace(vec![first.into(), second.into()]);
    let message = |secret: &str| {
        json!({
            "action":"discussion_reply", "discussion_id":id, "send_id":"proof",
            "body":format!("Print the proof {secret}")
        })
    };
    let sent = call(WORKFLOW_CONTROL, message(first)).await;
    assert_eq!(
        call(WORKFLOW_CONTROL, message(first)).await["already_sent"],
        true
    );
    assert!(
        d.dispatch(WORKFLOW_CONTROL, message(second), &ctx, "gateway")
            .await
            .is_err()
    );
    let post = call(
        WORKFLOW_INSPECT,
        json!({"view":"discussions","post_id":sent["post_id"]}),
    )
    .await;
    assert!(!post.to_string().contains(first));
    assert!(
        post["post"]["body"]
            .as_str()
            .unwrap()
            .contains("Print the proof")
    );
    let stored = state.storage.board_snapshot(run).await.unwrap();
    assert_eq!(stored.posts.len(), 3);
    assert!(!stored.posts[2].post.body.contains(first));
}

#[tokio::test(flavor = "multi_thread")]
async fn any_topic_keeps_board_reads_in_the_persons_place_on_the_named_run() {
    let (state, session) = sqlite_state_with_session().await;
    let other = state
        .topic_store
        .create(swage_storage::NewTopic {
            name: "Print".into(),
            slug: "print".into(),
        })
        .await
        .unwrap();
    let (run, writer) = team(&state, other.id).await;
    let member = Arc::new(ToolDispatcher::allow_all(vec![
        Arc::new(CONTROL.for_board_member()) as Arc<dyn Tool>,
    ]));
    let opening = member
        .dispatch(
            WORKFLOW_CONTROL,
            open(),
            &context(&state, writer, &member),
            "gateway",
        )
        .await
        .unwrap()
        .result;
    let id = &opening["discussion_id"];
    let d = dispatcher(&["workflow", BoardUse::ReadForPerson.name()]);
    let ctx = context(&state, session, &d);
    let read = async |mut args: Value| {
        args["view"] = json!("discussions");
        args["run_id"] = json!(run);
        args["for_person"] = json!(true);
        d.dispatch(WORKFLOW_INSPECT, args, &ctx, "gateway")
            .await
            .unwrap()
            .result
    };
    let list = read(json!({"any_topic":true})).await;
    assert_eq!(list["reading_as"], "operator");
    assert_eq!(&list["discussions"][0]["discussion_id"], id);
    assert_eq!(list, read(json!({})).await);
    assert_eq!(list, read(json!({"any_topic":false})).await);
    let changed = read(json!({"any_topic":true,"after_post_seq":0})).await;
    assert_eq!(changed["discussions"][0]["new_post_count"], 1);
    let page = read(json!({"any_topic":true,"discussion_id":id,"after_post_seq":0})).await;
    let post = read(json!({"any_topic":true,"post_id":id})).await;
    assert_eq!(post["post"]["body"], "Two columns?");
    assert_eq!(page["posts"][0], post["post"]);
    assert_eq!(
        post,
        read(json!({"any_topic":true,"post_id":id,"discussion_id":id})).await
    );

    for invalid in [
        json!({"view":"discussions","for_person":true,"any_topic":true}),
        json!({"view":"discussions","for_person":true,"run_id":run,"any_topic":"true"}),
    ] {
        assert!(
            d.dispatch(WORKFLOW_INSPECT, invalid, &ctx, "gateway")
                .await
                .is_err()
        );
    }

    let inspector = dispatcher(&["workflow"]);
    let args = json!({"view":"discussions","run_id":run,"for_person":true,"any_topic":true});
    assert!(matches!(
        inspector
            .dispatch(
                WORKFLOW_INSPECT,
                args.clone(),
                &context(&state, session, &inspector),
                "gateway"
            )
            .await,
        Err(ToolError::PermissionDenied { .. })
    ));
    // The hint cannot turn the worker into the person on its own run.
    assert!(
        d.dispatch(
            WORKFLOW_INSPECT,
            args,
            &context(&state, writer, &d),
            "gateway"
        )
        .await
        .is_err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn acting_for_the_person_needs_the_named_grant_and_a_fresh_yes_even_on_retry() {
    let (state, session) = sqlite_state_with_session().await;
    let topic = state
        .storage
        .get_session(session)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    let (run, writers) = team_with(&state, topic, &["writer"], &["research"]).await;
    let writer = writers[0];
    let target = |mut p: Value| {
        p["run_id"] = json!(run);
        p["for_person"] = json!(true);
        p
    };
    let read = target(json!({"view":"discussions"}));
    let send = target(open());
    let broad = dispatcher(&["*", "workflow", "workflow_question"]);
    let ctx = context(&state, session, &broad);
    for (tool, args) in [
        (WORKFLOW_INSPECT, read.clone()),
        (WORKFLOW_CONTROL, send.clone()),
    ] {
        assert!(matches!(
            broad.dispatch(tool, args, &ctx, "gateway").await,
            Err(ToolError::PermissionDenied { .. })
        ));
    }

    let grant = BoardUse::TakePartForPerson.name();
    let d = dispatcher(&[grant, BoardUse::ReadForPerson.name()]);
    let ctx = context(&state, session, &d);
    let worker = context(&state, writer, &d).with_call_admission(Default::default());
    let strategy = crate::tool_executor::GatewayExecutionStrategy::new(
        None,
        tokio::sync::mpsc::unbounded_channel().0,
        None,
        state.secret_manager.clone(),
        state.storage.clone(),
        Some(state.clone()),
    );
    let reviewed = Arc::into_inner(dispatcher(&[grant]))
        .unwrap()
        .with_execution_strategy(Arc::new(strategy));
    let asker = context(&state, session, &d).with_call_admission(Default::default());
    let mut duplicate = send.clone();
    duplicate["request_work"] = json!([
        {"to":"@research","task":"Look at print prices"},
        {"to":"RESEARCH","task":"Look at postage"}
    ]);
    assert!(matches!(
        reviewed
            .dispatch(WORKFLOW_CONTROL, duplicate, &asker, "gateway")
            .await,
        Err(ToolError::InvalidParameters { .. })
    ));
    assert!(matches!(
        reviewed
            .dispatch(WORKFLOW_CONTROL, send.clone(), &asker, "gateway")
            .await,
        Err(ToolError::RequiresApproval { .. })
    ));
    assert!(
        reviewed
            .approval_note(WORKFLOW_CONTROL, &send, &asker)
            .await
            .unwrap()
            .contains(&run.to_string())
    );
    let refusal = reviewed
        .dispatch(WORKFLOW_CONTROL, send.clone(), &worker, "gateway")
        .await
        .unwrap_err();
    assert!(
        refusal
            .to_string()
            .contains(crate::stand_in::not_for_own_work().message())
    );
    // A refused read leaves nothing waiting for the person to do.
    let unread = d
        .dispatch(WORKFLOW_INSPECT, read.clone(), &worker, "gateway")
        .await
        .unwrap_err();
    assert!(
        !unread
            .to_string()
            .contains(crate::stand_in::not_for_own_work().message())
    );
    assert!(
        d.dispatch_approved(WORKFLOW_CONTROL, send.clone(), &worker, "gateway")
            .await
            .is_err()
    );

    let act = async |p| {
        let ToolError::RequiresApproval { call } = d
            .dispatch(WORKFLOW_CONTROL, p, &ctx, "gateway")
            .await
            .unwrap_err()
        else {
            panic!("a change for the person needs a fresh approval")
        };
        assert!(matches!(&call.subject, QuestionSubject::ToolCall { tool, .. } if tool == grant));
        assert!(d.asks_each_time(&call.subject, &call.name, &call.arguments));
        d.dispatch_approved(&call.name, call.arguments, &ctx, "gateway")
            .await
            .unwrap()
            .result
    };
    let inspect = async |p| {
        d.dispatch(WORKFLOW_INSPECT, p, &ctx, "gateway")
            .await
            .unwrap()
            .result
    };
    let first = act(send.clone()).await;
    let id = &first["discussion_id"];
    assert_eq!(act(send).await["already_sent"], true);
    for (action, following) in [
        ("discussion_leave", false),
        ("discussion_follow", true),
        ("discussion_leave", false),
    ] {
        let changed = act(target(json!({"action":action,"discussion_id":id}))).await;
        assert_eq!(changed["following"], following);
    }
    let reply = act(target(json!({"action":"discussion_reply","discussion_id":id,"reply_to":id,"send_id":"one","body":"  Just one.  "}))).await;
    assert_eq!(reply["following"], false);
    let changed = inspect(target(
        json!({"view":"discussions","after_post_seq":first["seq"]}),
    ))
    .await;
    assert_eq!(changed["reading_as"], "operator");
    assert_eq!(changed["discussions"][0]["new_post_count"], 1);
    assert_eq!(changed["discussions"][0]["post_count"], 2);
    let discussion = inspect(target(json!({"view":"discussions","discussion_id":id}))).await;
    assert_eq!(discussion["following"], false);
    let post = inspect(target(
        json!({"view":"discussions","post_id":reply["post_id"]}),
    ))
    .await;
    assert_eq!(post["post"], discussion["posts"][1]);
    assert_eq!(post["post"]["body"], "  Just one.  ");
    assert_eq!(post["post"]["author"], "operator");
    assert_eq!(&post["post"]["reply_to"], id);
    assert!(post["post"]["sent_by"].is_string());
    let other = state
        .storage
        .create_session(fixtures::new_session(topic))
        .await
        .unwrap();
    let other_ctx = context(&state, other.id, &d);
    let another = d
        .dispatch_approved(WORKFLOW_CONTROL, target(open()), &other_ctx, "gateway")
        .await
        .unwrap()
        .result;
    assert_eq!(another["already_sent"], false);
    assert_ne!(&another["discussion_id"], id);
    let linked_post = |discussion: &Value| {
        target(json!({
            "view":"discussions","discussion_id":discussion,"post_id":reply["post_id"]
        }))
    };
    assert_eq!(inspect(linked_post(id)).await, post);
    assert!(
        d.dispatch(
            WORKFLOW_INSPECT,
            linked_post(&another["discussion_id"]),
            &ctx,
            "gateway"
        )
        .await
        .is_err()
    );
    let saved = state.storage.board_snapshot(run).await.unwrap();
    assert_eq!(saved.posts[1].source.session_id, Some(session));
    state
        .storage
        .update_workflow_run_state(run, "completed", None, None, None)
        .await
        .unwrap();
    assert_eq!(inspect(read).await["ended"], true);
    let follow = target(json!({"action":"discussion_follow","discussion_id":id}));
    let refusal = reviewed
        .dispatch(WORKFLOW_CONTROL, follow.clone(), &asker, "gateway")
        .await
        .unwrap_err();
    assert!(matches!(refusal, ToolError::InvalidParameters { .. }));
    let refusal = d
        .dispatch_approved(WORKFLOW_CONTROL, follow, &ctx, "gateway")
        .await
        .unwrap_err();
    assert!(matches!(refusal, ToolError::InvalidParameters { .. }));
}

/// The first yes sets the specialist to work. A yes to the same send again
/// would not, so the person is not told that it would.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_send_is_not_put_to_the_person_as_new_work() {
    let (state, session) = sqlite_state_with_session().await;
    let topic = state.storage.get_session(session).await.unwrap();
    let topic = topic.unwrap().topic_id;
    let (run, _) = team_with(&state, topic, &["writer"], &["research"]).await;
    let d = dispatcher(&[BoardUse::TakePartForPerson.name()]);
    let ctx = context(&state, session, &d);
    let mut asked = open();
    asked["run_id"] = json!(run);
    asked["for_person"] = json!(true);
    asked["request_work"] = json!([{"to":"@research","task":"Look at print prices"}]);
    let note = async || {
        let note = d.approval_note(WORKFLOW_CONTROL, &asked, &ctx).await;
        note.unwrap()
    };
    let send = async || {
        d.dispatch_approved(WORKFLOW_CONTROL, asked.clone(), &ctx, "gateway")
            .await
            .unwrap()
            .result
    };
    assert!(note().await.contains("@research"));
    assert_eq!(send().await["already_sent"], false);
    let again = note().await;
    assert!(!again.contains("@research"), "{again}");
    assert!(again.contains(&run.to_string()), "{again}");
    assert_eq!(send().await["already_sent"], true);
}

#[test]
fn a_worker_notice_only_names_the_board_tools_that_survive_the_rules() {
    let read = BoardUse::Read.name();
    let post = BoardUse::TakePart.name();
    let rules = swage_config::ToolPermissionConfig {
        allow: vec!["*".into()],
        deny: vec!["workflow_control".into()],
        bundles: Default::default(),
        require_approval: Vec::new(),
    };
    assert!(crate::turn::permits_tool(&rules, read));
    assert!(!crate::turn::permits_tool(&rules, post));
    assert!(!crate::turn::permits_tool(
        &rules,
        BoardUse::ReadForPerson.name()
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_inspector_cannot_read_a_teams_board_through_the_journal() {
    let (state, session) = sqlite_state_with_session().await;
    let topic = state
        .storage
        .get_session(session)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    let starter = dispatcher(&["workflow_run"]);
    let script = r#"
        const worker = await session();
        await openBoard({workers:[{
            worker_id:worker.workerId, address:"layout-editor", responsibility:"Ink proofs"
        }]});
        try {
            await openDiscussion({title:"Wrong team",body:"Reject this",followers:["absent-editor"]});
        } catch (error) {
            if (error.name !== "BoardError") throw error;
        }
        await openDiscussion({title:"Edition colour",body:args.copy,followers:["layout-editor"]});
        await awaitEvent({kinds:["press.ready"]});
    "#;
    let run = starter
        .dispatch(
            WORKFLOW_RUN,
            json!({"source":script,"args":{"copy":"Use magenta"},"wait":true}),
            &context(&state, session, &starter),
            "gateway",
        )
        .await
        .unwrap()
        .result;
    assert_eq!(run["state"], "parked", "{run}");
    let id = &run["id"];
    let run_id = serde_json::from_value(id.clone()).unwrap();
    let team = state.storage.board_snapshot(run_id).await.unwrap();
    assert_eq!(team.posts.len(), 1);
    assert_eq!(team.posts[0].post.body, "Use magenta");
    let observer = state
        .storage
        .create_session(fixtures::new_session(topic))
        .await
        .unwrap();
    let tools = dispatcher(&["workflow"]);
    let ctx = context(&state, observer.id, &tools);
    let call = async |name: &str, args: Value| {
        tools
            .dispatch(name, args, &ctx, "gateway")
            .await
            .unwrap()
            .result
    };
    let journal = call(
        WORKFLOW_INSPECT,
        json!({"view":"journal","any_topic":true,"run_id":id}),
    )
    .await;
    assert_eq!(&journal["run"]["id"], id);
    assert!(journal.to_string().contains("press.ready"));
    let previous = call(
        "workflow",
        json!({"operation":"get_workflow_run","path":{"id":id}}),
    )
    .await;
    let listing = call(
        "workflow",
        json!({"operation":"list_workflow_runs","path":{"id":topic}}),
    )
    .await;
    let stopped = call(
        "workflow",
        json!({"operation":"cancel_workflow_run","path":{"id":id}}),
    )
    .await;
    for view in [journal, previous, listing, stopped] {
        let text = view.to_string();
        assert!(text.contains(&run_id.to_string()));
        for private in [
            "layout-editor",
            "Ink proofs",
            "absent-editor",
            "Wrong team",
            "Reject this",
            "Edition colour",
            "Use magenta",
            &team.posts[0].id.to_string(),
        ] {
            assert!(!text.contains(private), "{private} in {text}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_board_call_keeps_its_inputs_private_even_without_a_directory() {
    let (state, session) = sqlite_state_with_session().await;
    let store = state.storage.as_ref();
    let topic = store.get_session(session).await.unwrap().unwrap().topic_id;
    let create = async |copy: &str| {
        let mut run = fixtures::new_workflow_run(topic);
        run.args = json!({"copy":copy});
        store.create_workflow_run(run).await.unwrap().id
    };
    let public = create("ordinary input").await;
    let failed = create("private input").await;
    // Exercise the reader with a stored request containing the full action.
    let request = json!({
        "action":"open_discussion", "title":"Cover", "body":"unpublished proof",
        "followers":["press-editor"]
    });
    store
        .create_failed_workflow_journal_entry(
            swage_storage::NewWorkflowJournalIntent {
                run_id: failed,
                seq: 1,
                kind: "board".into(),
                args_hash: swage_workflow::journal_args_hash(&request),
                request,
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            },
            "No member called press-editor",
        )
        .await
        .unwrap();

    let tools = dispatcher(&["workflow"]);
    let ctx = context(&state, session, &tools);
    let journal = tools
        .dispatch(
            WORKFLOW_INSPECT,
            json!({"view":"journal","any_topic":true,"run_id":failed}),
            &ctx,
            "gateway",
        )
        .await
        .unwrap()
        .result;
    assert_eq!(
        journal["journal"][0]["request"],
        json!({"action":"open_discussion"})
    );
    assert!(journal["run"]["source"].is_null());
    let listing = tools
        .dispatch(
            "workflow",
            json!({"operation":"list_workflow_runs","path":{"id":topic}}),
            &ctx,
            "gateway",
        )
        .await
        .unwrap()
        .result;
    let runs = listing["runs"].as_array().unwrap();
    let run = |id| runs.iter().find(|r| r["id"] == json!(id)).unwrap();
    assert_eq!(run(public)["args"]["copy"], "ordinary input");
    assert!(run(public)["source"].is_string());
    assert!(run(failed)["source"].is_null());
    for view in [journal, listing] {
        for private in ["private input", "unpublished proof", "press-editor"] {
            assert!(!view.to_string().contains(private), "{view}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prepared_request_leaves_the_correction_for_the_next_worker_turn() {
    use crate::workflow::{BoardAccess, BoardCaller, board_posts};
    use swage_protocol::client::workflow::board::{
        BoardDeliveryState, BoardDestination, BoardPostRequest,
    };
    use swage_storage::{NewThread, NewTurn, ThreadStore, TurnState};

    let (state, person) = sqlite_state_with_session().await;
    let store = state.storage.as_ref();
    let topic = store.get_session(person).await.unwrap().unwrap().topic_id;
    let (run, writer) = team(&state, topic).await;
    let session = store.get_session(writer).await.unwrap().unwrap();
    let thread = ThreadStore::create(
        store,
        NewThread {
            session_id: writer,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let d = Arc::new(ToolDispatcher::allow_all(vec![
        Arc::new(CONTROL.for_board_member()) as Arc<dyn Tool>,
    ]));
    let opening = d
        .dispatch(
            WORKFLOW_CONTROL,
            open(),
            &context(&state, writer, &d),
            "gateway",
        )
        .await
        .unwrap()
        .result;
    let discussion_id = serde_json::from_value(opening["discussion_id"].clone()).unwrap();
    let operator = BoardAccess::resolve(store, run, BoardCaller::Operator)
        .await
        .unwrap();
    let prompt = async || {
        board_posts(&state, writer, Some(&d))
            .await
            .unwrap()
            .waiting
            .unwrap_or_default()
    };
    for (outcome, contributed) in [
        ("succeeded", false),
        ("interrupted", true),
        ("failed", true),
    ] {
        let correction = format!("Change the margin for {outcome}");
        let post = operator
            .send(
                &state,
                BoardPostRequest {
                    request_id: Uuid::new_v4(),
                    destination: BoardDestination::Discussion { discussion_id },
                    body: correction.clone(),
                    addressed: vec![],
                    answers: None,
                    reply_to: None,
                },
                vec![],
            )
            .await
            .unwrap()
            .post
            .id;
        let input = prompt().await;
        assert!(input.contains(&correction));
        let turn = store
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: session.agent_id.clone(),
                state: TurnState::Processing,
                user_input: Some(input.clone()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let record = async |status: &str, output: bool, request: Value| {
            let report = json!({"provider_attempts":[{
                "round":0,"outcome":status,"contributed_output":output,"request":request
            }]});
            store
                .store_snapshot(turn.id, &report.to_string())
                .await
                .unwrap();
            store
                .board_snapshot(run)
                .await
                .unwrap()
                .deliveries
                .into_iter()
                .find(|d| d.post_id == post)
                .unwrap()
                .delivery
        };
        let program = json!({"program":"codex","prompt":input});
        let provider = json!({"provider":"generic","body":{"messages":[input]}});
        for (status, request) in [
            ("outstanding", program.clone()),
            ("not_sent", program.clone()),
            ("interrupted", program.clone()),
            ("outstanding", provider.clone()),
            ("failed", provider.clone()),
            ("succeeded", json!({"body":{"messages":["Continue"]}})),
            (
                "succeeded",
                json!({"body":{"messages":[format!(
                    "Run {run}, discussion {discussion_id}, in reply to post_id {post}"
                )]}}),
            ),
        ] {
            assert!(matches!(
                record(status, false, request).await,
                BoardDeliveryState::Waiting
            ));
            assert!(prompt().await.contains(&correction));
        }
        let request = if contributed { provider } else { program };
        if contributed {
            // Without surviving reply text or tool calls (e.g. reasoning-only
            // failure before a fallback takes over), a failed/interrupted
            // attempt must not consume the delivery.
            assert!(matches!(
                record(outcome, contributed, request.clone()).await,
                BoardDeliveryState::Waiting
            ));
            store
                .append_message(swage_storage::model::AppendMessage {
                    client_id: None,
                    thread_id: thread.id,
                    turn_id: Some(turn.id),
                    role: swage_core::Role::Assistant,
                    origin: swage_storage::MessageOrigin::Assistant,
                    delivered: false,
                    content: "Partial reply".into(),
                    attachments: vec![],
                    agent_id: session.agent_id.clone(),
                })
                .await
                .unwrap();
        }
        assert!(matches!(record(outcome,contributed,request).await,
            BoardDeliveryState::Sent{turn_id,notice_only:false,..} if turn_id==turn.id));
        assert!(prompt().await.is_empty());
        store
            .update_turn_state(turn.id, TurnState::Completed)
            .await
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn board_read_during_a_busy_turn_counts_only_the_posts_sent_to_the_model() {
    use crate::workflow::{BoardAccess, BoardCaller, board_posts};
    use swage_protocol::client::workflow::board::{
        BoardDeliveryState, BoardDestination, BoardPostRequest,
    };
    use swage_storage::{NewThread, NewTurn, ThreadStore, TurnState};

    let (state, person) = sqlite_state_with_session().await;
    let store = state.storage.as_ref();
    let topic = store.get_session(person).await.unwrap().unwrap().topic_id;
    let (run, writer) = team(&state, topic).await;
    let session = store.get_session(writer).await.unwrap().unwrap();
    let thread = ThreadStore::create(
        store,
        NewThread {
            session_id: writer,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let d = Arc::new(ToolDispatcher::allow_all(vec![
        Arc::new(CONTROL.for_board_member()) as Arc<dyn Tool>,
        Arc::new(INSPECT.for_board_member()),
    ]));
    let ctx = context(&state, writer, &d);
    let opening = d
        .dispatch(WORKFLOW_CONTROL, open(), &ctx, "gateway")
        .await
        .unwrap()
        .result;
    let discussion_id = serde_json::from_value(opening["discussion_id"].clone()).unwrap();
    let operator = BoardAccess::resolve(store, run, BoardCaller::Operator)
        .await
        .unwrap();
    let turn = store
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: session.agent_id.clone(),
            state: TurnState::Processing,
            user_input: Some("Draft".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let send = async |body: &str, reply_to| {
        operator
            .send(
                &state,
                BoardPostRequest {
                    request_id: Uuid::new_v4(),
                    destination: BoardDestination::Discussion { discussion_id },
                    body: body.into(),
                    addressed: vec![],
                    answers: None,
                    reply_to,
                },
                vec![],
            )
            .await
            .unwrap()
            .post
            .id
    };
    let first = send("Do not trim.", None).await;
    let second = send("On page \"two\".\nTry indigo.", Some(first)).await;
    let inspect = async |args| {
        d.dispatch(WORKFLOW_INSPECT, args, &ctx, "gateway")
            .await
            .unwrap()
            .result
    };
    let post = inspect(json!({"view":"discussions","post_id":second})).await;
    let page = inspect(json!({"view":"discussions","discussion_id":discussion_id})).await;
    let send_result = async |result: Value| {
        let request = json!({"body":{"messages":[{"role":"tool","content":result.to_string()}]}});
        let report =
            json!({"provider_attempts":[{"round":1,"outcome":"succeeded","request":request}]});
        store
            .store_snapshot(turn.id, &report.to_string())
            .await
            .unwrap();
    };
    let prompt = async || {
        board_posts(&state, writer, Some(&d))
            .await
            .unwrap()
            .waiting
            .unwrap_or_default()
    };
    assert!(prompt().await.contains("Try indigo."));
    send_result(post).await;
    let next = prompt().await;
    assert!(next.contains("Do not trim."));
    assert!(!next.contains("Try indigo."));
    send_result(page).await;
    assert!(prompt().await.is_empty());
    // Those reads already have a place in the worker's tool history.
    assert!(
        board_posts(&state, writer, Some(&d))
            .await
            .unwrap()
            .earlier
            .is_empty()
    );
    let board = store.board_snapshot(run).await.unwrap();
    assert_eq!(board.deliveries.len(), 2);
    for item in board.deliveries {
        assert!(
            matches!(item.delivery,BoardDeliveryState::Sent{turn_id,notice_only:false,..} if turn_id==turn.id)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_starting_conversation_can_speak_for_the_person_on_the_board_only() {
    let (state, session) = sqlite_state_with_session().await;
    let d = dispatcher(&[
        "workflow_run",
        "workflow_run_status",
        "workflow_question",
        BoardUse::ReadForPerson.name(),
        BoardUse::TakePartForPerson.name(),
    ]);
    let ctx = context(&state, session, &d);
    let source = r#"
        await openBoard({workers:[]});
        await openDiscussion({title:"Edition",body:"Print on linen"});
        return await hold({content:"Publish?",verdicts:["yes","no"]});
    "#;
    let run = d
        .dispatch(
            WORKFLOW_RUN,
            json!({"source":source,"wait":true}),
            &ctx,
            "gateway",
        )
        .await
        .unwrap()
        .result;
    let id = &run["id"];
    let read = json!({"view":"discussions","run_id":id,"for_person":true});
    let listing = d
        .dispatch(WORKFLOW_INSPECT, read, &ctx, "gateway")
        .await
        .unwrap()
        .result;
    assert_eq!(listing["reading_as"], "operator");
    let discussion = &listing["discussions"][0]["discussion_id"];
    let snapshot = async || {
        state
            .storage
            .board_snapshot(serde_json::from_value(id.clone()).unwrap())
            .await
            .unwrap()
    };
    for action in ["discussion_follow", "discussion_reply", "discussion_leave"] {
        let mut args =
            json!({"for_person":true,"run_id":id,"action":action,"discussion_id":discussion});
        if action == "discussion_reply" {
            args["body"] = json!("Use cotton.");
            args["send_id"] = json!("cotton");
        }
        let ToolError::RequiresApproval { call } = d
            .dispatch(WORKFLOW_CONTROL, args, &ctx, "gateway")
            .await
            .unwrap_err()
        else {
            panic!("each board change must ask")
        };
        assert!(d.asks_each_time(&call.subject, &call.name, &call.arguments));
        if action == "discussion_reply" {
            assert_eq!(snapshot().await.posts.len(), 1);
        }
        let result = d
            .dispatch_approved(&call.name, call.arguments, &ctx, "gateway")
            .await
            .unwrap()
            .result;
        assert_eq!(result["following"], action != "discussion_leave");
    }
    let board = snapshot().await;
    assert_eq!(board.posts[1].source.session_id, Some(session));
    assert_eq!(board.posts[1].post.body, "Use cotton.");
    let question = &run["questions"][0];
    assert_eq!(question["asks"], "Publish?");
    let answer = json!({"action":"answer","question_id":question["question_id"],"verdict":"yes","for_person":true});
    assert!(
        d.dispatch_approved(WORKFLOW_CONTROL, answer, &ctx, "gateway")
            .await
            .is_err()
    );
    assert_eq!(
        state
            .storage
            .open_workflow_questions(board.directory.run_id)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn quoted_post_heading_in_tool_result_does_not_mark_original_delivered() {
    use crate::workflow::{BoardAccess, BoardCaller, board_posts};
    use swage_core::board_post::heading;
    use swage_protocol::client::workflow::board::{
        BoardDeliveryState, BoardDestination, BoardPostRequest,
    };
    use swage_storage::{NewThread, NewTurn, ThreadStore, TurnState};

    let (state, person) = sqlite_state_with_session().await;
    let store = state.storage.as_ref();
    let topic = store.get_session(person).await.unwrap().unwrap().topic_id;
    let (run, writer) = team(&state, topic).await;
    let session = store.get_session(writer).await.unwrap().unwrap();
    let thread = ThreadStore::create(
        store,
        NewThread {
            session_id: writer,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let d = Arc::new(ToolDispatcher::allow_all(vec![
        Arc::new(CONTROL.for_board_member()) as Arc<dyn Tool>,
        Arc::new(INSPECT.for_board_member()),
    ]));
    let ctx = context(&state, writer, &d);
    let opening = d
        .dispatch(WORKFLOW_CONTROL, open(), &ctx, "gateway")
        .await
        .unwrap()
        .result;
    let discussion_id = serde_json::from_value(opening["discussion_id"].clone()).unwrap();
    let operator = BoardAccess::resolve(store, run, BoardCaller::Operator)
        .await
        .unwrap();
    let turn = store
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: session.agent_id.clone(),
            state: TurnState::Processing,
            user_input: Some("Draft".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let original = operator
        .send(
            &state,
            BoardPostRequest {
                request_id: Uuid::new_v4(),
                destination: BoardDestination::Discussion { discussion_id },
                body: "Original correction.".into(),
                addressed: vec![],
                answers: None,
                reply_to: None,
            },
            vec![],
        )
        .await
        .unwrap()
        .post;
    let quoting = operator
        .send(
            &state,
            BoardPostRequest {
                request_id: Uuid::new_v4(),
                destination: BoardDestination::Discussion { discussion_id },
                body: format!("Quoting {} in a reply.", heading(original.id, original.seq)),
                addressed: vec![],
                answers: None,
                reply_to: Some(original.id),
            },
            vec![],
        )
        .await
        .unwrap()
        .post;
    let inspect = async |args| {
        d.dispatch(WORKFLOW_INSPECT, args, &ctx, "gateway")
            .await
            .unwrap()
            .result
    };
    let only_quoting = inspect(json!({"view":"discussions","post_id":quoting.id})).await;
    let request = json!({"body":{"messages":[{"role":"tool","content":only_quoting.to_string()}]}});
    let report = json!({"provider_attempts":[{"round":1,"outcome":"succeeded","request":request}]});
    store
        .store_snapshot(turn.id, &report.to_string())
        .await
        .unwrap();
    let board = store.board_snapshot(run).await.unwrap();
    let orig_delivery = board
        .deliveries
        .iter()
        .find(|d| d.post_id == original.id)
        .unwrap();
    assert!(
        matches!(orig_delivery.delivery, BoardDeliveryState::Waiting),
        "quoting a post heading in another post must leave the original waiting, got {:?}",
        orig_delivery.delivery
    );
    assert!(
        board_posts(&state, writer, Some(&d))
            .await
            .unwrap()
            .waiting
            .unwrap_or_default()
            .contains("Original correction.")
    );
    let page = inspect(json!({"view":"discussions","discussion_id":discussion_id})).await;
    let page_request = json!({"body":{"messages":[{"role":"tool","content":page.to_string()}]}});
    let page_report =
        json!({"provider_attempts":[{"round":2,"outcome":"succeeded","request":page_request}]});
    store
        .store_snapshot(turn.id, &page_report.to_string())
        .await
        .unwrap();
    let board = store.board_snapshot(run).await.unwrap();
    let orig_delivery = board
        .deliveries
        .iter()
        .find(|d| d.post_id == original.id)
        .unwrap();
    assert!(
        matches!(
            orig_delivery.delivery,
            BoardDeliveryState::Sent {
                notice_only: false,
                ..
            }
        ),
        "reading the full discussion page containing both posts must mark the original read in full, got {:?}",
        orig_delivery.delivery
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_childs_board_inputs_stay_private_in_the_callers_journal_and_run_list() {
    let (state, session) = sqlite_state_with_session().await;
    let store = state.storage.as_ref();
    let topic = store.get_session(session).await.unwrap().unwrap().topic_id;
    let _root = crate::skill::TestSkillRootGuard::empty(topic);
    for (name, source) in [
        (
            "publish",
            r#"await openBoard({workers:[]});
          await openDiscussion({title:"Proof", body:args.copy});
          return "sent";"#,
        ),
        ("ordinary", "return args.issue;"),
    ] {
        store
            .create_workflow_script(swage_storage::NewWorkflowScript {
                topic_id: topic,
                name: name.into(),
                description: String::new(),
                source: source.into(),
                delivery_grant: None,
                captured_sources_grant: false,
                authoring_session_id: None,
                limits_handed_on: None,
                held_by: None,
            })
            .await
            .unwrap();
    }
    let tools = dispatcher(&["workflow_run", "workflow"]);
    let ctx = context(&state, session, &tools);
    let call = async |name: &str, p: Value| {
        tools
            .dispatch(name, p, &ctx, "gateway")
            .await
            .unwrap()
            .result
    };
    let run = call(
        WORKFLOW_RUN,
        json!({
            "source":r#"await workflow("ordinary", {issue:"August"});
                        return await workflow("publish", {copy:args.copy + " on ivory"});"#,
            "args":{"copy":"Unpublished draft"},"wait":true
        }),
    )
    .await;
    assert_eq!(run["state"], "completed", "{run}");
    let id = &run["id"];
    let run_id = serde_json::from_value(id.clone()).unwrap();
    assert!(store.workflow_board(run_id).await.unwrap().is_none());
    let journal = store.list_workflow_journal(run_id).await.unwrap();
    let sent = journal
        .iter()
        .find(|e| e.request["name"] == "publish")
        .unwrap();
    let child = store
        .find_child_workflow_run(run_id, sent.seq)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store.board_snapshot(child.id).await.unwrap().posts[0]
            .post
            .body,
        "Unpublished draft on ivory"
    );
    assert_eq!(sent.request["args"], child.args);
    let person = crate::workflow::get_run(
        axum::extract::State(state.clone()),
        crate::error::Path(run_id),
    )
    .await
    .unwrap()
    .0;
    let original = person
        .journal
        .iter()
        .find(|entry| entry.id == sent.id)
        .unwrap();
    assert_eq!(original.request["args"], child.args);

    let inspect = call(
        WORKFLOW_INSPECT,
        json!({"view":"journal","any_topic":true,"run_id":id}),
    )
    .await;
    let entries = inspect["journal"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e["request"]["args"]["issue"] == "August"),
        "{inspect}"
    );
    assert!(
        entries
            .iter()
            .any(|e| e["request"]["name"] == "publish" && e["result"]["output"] == "sent")
    );
    for view in [
        inspect,
        call(
            "workflow",
            json!({"operation":"get_workflow_run","path":{"id":id}}),
        )
        .await,
        call(
            "workflow",
            json!({"operation":"list_workflow_runs","path":{"id":topic}}),
        )
        .await,
    ] {
        for word in ["Unpublished draft", "on ivory"] {
            assert!(!view.to_string().contains(word), "{view}");
        }
    }
}

fn member_tools() -> Arc<ToolDispatcher> {
    Arc::new(ToolDispatcher::allow_all(vec![
        Arc::new(CONTROL.for_board_member()) as Arc<dyn Tool>,
        Arc::new(INSPECT.for_board_member()),
    ]))
}

/// A question between two workers stays between them, waits for the one it
/// was put to, and shows its asker the answer that settled it.
#[tokio::test(flavor = "multi_thread")]
async fn workers_ask_and_answer_each_other_in_private() {
    let (state, person) = sqlite_state_with_session().await;
    let store = state.storage.as_ref();
    let topic = store.get_session(person).await.unwrap().unwrap().topic_id;
    let (run, sessions) = team_of(&state, topic, &["writer", "checker"]).await;
    let d = member_tools();
    let (writer, checker) = (
        context(&state, sessions[0], &d),
        context(&state, sessions[1], &d),
    );
    let messages = json!({"view":"messages"});
    let ask = json!({
        "action":"message_member", "to":"@Checker", "needs_answer":true,
        "body":"May the last field be missing?", "send_id":"last-field"
    });
    let send = async |args: Value, from: &GatewayToolContext| {
        d.dispatch(WORKFLOW_CONTROL, args, from, "gateway")
            .await
            .map(|sent| sent.result)
    };
    let read = async |args: Value, by: &GatewayToolContext| {
        d.dispatch(WORKFLOW_INSPECT, args, by, "gateway")
            .await
            .unwrap()
            .result
    };

    let question = send(ask.clone(), &writer).await.unwrap();
    assert_eq!(sent_to(&question), json!(["checker"]));
    assert_eq!(question["recipients"][0]["status"], "waiting");
    assert!(question.get("discussion_id").is_none());
    let again = send(ask, &writer).await.unwrap();
    assert_eq!(again["already_sent"], true);
    assert_eq!(again["post_id"], question["post_id"]);

    let waiting = read(messages.clone(), &checker).await;
    assert_eq!(waiting["to_answer"].as_array().unwrap().len(), 1);
    assert_eq!(waiting["to_answer"][0]["post_id"], question["post_id"]);
    assert_eq!(
        waiting["posts"][0]["body"],
        "May the last field be missing?"
    );
    assert_eq!(waiting["posts"][0]["author"], "writer");
    assert_eq!(waiting["asked"], json!([]));
    let open = read(messages.clone(), &writer).await;
    assert_eq!(open["to_answer"], json!([]));
    assert_eq!(open["asked"][0]["post_id"], question["post_id"]);
    assert!(open["asked"][0]["recipients"][0]["answer_post_id"].is_null());
    // The turn the checker is given next opens with the question.
    let turn = crate::workflow::board_posts(&state, sessions[1], Some(&d))
        .await
        .unwrap()
        .waiting
        .unwrap();
    assert!(turn.contains("May the last field be missing?"));
    assert!(turn.contains(question["post_id"].as_str().unwrap()));

    // The person is on every board, and this is not theirs to see.
    let directory = store.workflow_board(run).await.unwrap().unwrap();
    let operator = directory
        .members
        .iter()
        .find(|m| m.address == "operator")
        .unwrap();
    let theirs = store
        .board_snapshot_for(run, Some(operator.id))
        .await
        .unwrap();
    assert!(theirs.posts.is_empty() && theirs.deliveries.is_empty());

    let answer = |send_id: &str| {
        json!({
            "action":"answer_member", "reply_to":question["post_id"],
            "body":"Yes, read it as null.", "send_id":send_id
        })
    };
    // Only the member a question was put to can answer it.
    assert!(send(answer("own"), &writer).await.is_err());
    let answered = send(answer("null"), &checker).await.unwrap();
    assert_eq!(sent_to(&answered), json!(["writer"]));
    assert!(answered.get("discussion_id").is_none());
    let refused = send(answer("second"), &checker).await.unwrap_err();
    assert!(
        refused
            .to_string()
            .contains(crate::workflow::QUESTION_ANSWERED)
    );

    let settled = read(messages.clone(), &writer).await;
    assert_eq!(
        settled["asked"][0]["recipients"][0]["answer_post_id"],
        answered["post_id"]
    );
    assert_eq!(settled["posts"][1]["answers"], question["post_id"]);
    assert_eq!(read(messages, &checker).await["to_answer"], json!([]));
    let one = read(
        json!({"view":"messages","post_id":answered["post_id"]}),
        &writer,
    )
    .await;
    assert_eq!(one["post"]["body"], "Yes, read it as null.");
}

/// Naming a member in a post reaches them once and leaves what they follow
/// alone. The words of a post never do, and a name nobody has posts nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_named_member_is_sent_a_post_without_following() {
    let (state, person) = sqlite_state_with_session().await;
    let store = state.storage.as_ref();
    let topic = store.get_session(person).await.unwrap().unwrap().topic_id;
    let (run, sessions) = team_of(&state, topic, &["writer", "checker"]).await;
    let d = member_tools();
    let (writer, checker) = (
        context(&state, sessions[0], &d),
        context(&state, sessions[1], &d),
    );
    let send = async |args: Value, from: &GatewayToolContext| {
        d.dispatch(WORKFLOW_CONTROL, args, from, "gateway")
            .await
            .map(|sent| sent.result)
    };
    let opened = send(
        json!({
            "action":"discussion_open", "title":"Fields", "send_id":"fields",
            "body":"> @checker wrote: leave it out"
        }),
        &writer,
    )
    .await
    .unwrap();
    assert_eq!(sent_to(&opened), json!([]));
    let id = &opened["discussion_id"];
    let reply = |send_id: &str, mention: Value, ask: Value| {
        json!({
            "action":"discussion_reply", "discussion_id":id, "send_id":send_id,
            "body":"Is the last field a date?", "mention":mention, "ask":ask
        })
    };
    let refused = send(
        reply("typo", json!(["chekcer"]), json!(["checker"])),
        &writer,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        refused.contains("chekcer") && refused.contains("checker") && refused.contains("operator"),
        "{refused}"
    );
    assert!(!refused.contains("writer"), "{refused}");
    assert_eq!(store.board_snapshot(run).await.unwrap().posts.len(), 1);

    // Named and asked in one post is still one delivery.
    let asked = send(
        reply("date", json!(["checker", "operator"]), json!(["checker"])),
        &writer,
    )
    .await
    .unwrap();
    assert_eq!(sent_to(&asked), json!(["checker", "operator"]));
    let answered = send(
        json!({
            "action":"answer_member", "reply_to":asked["post_id"],
            "body":"It is a date.", "send_id":"it-is"
        }),
        &checker,
    )
    .await
    .unwrap();
    assert_eq!(&answered["discussion_id"], id);
    assert_eq!(sent_to(&answered), json!(["writer"]));
    assert_eq!(answered["following"], false);
    let read = d
        .dispatch(
            WORKFLOW_INSPECT,
            json!({"view":"discussions","discussion_id":id}),
            &writer,
            "gateway",
        )
        .await
        .unwrap()
        .result;
    assert_eq!(read["followers"], json!(["writer"]));
    let checked = read["posts"][1]["recipients"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["address"] == "checker")
        .unwrap();
    assert_eq!(checked["answer_post_id"], answered["post_id"]);
}

/// A worker asks a specialist for work on purpose or not at all. Everyone on
/// the board can see how the work stands and read what came of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_asks_a_specialist_for_work_and_a_colleague_reads_the_findings() {
    let (state, person) = sqlite_state_with_session().await;
    let store = state.storage.as_ref();
    let topic = store.get_session(person).await.unwrap().unwrap().topic_id;
    let (run, sessions) = team_with(&state, topic, &["writer", "checker"], &["research"]).await;
    let d = member_tools();
    let (writer, checker) = (
        context(&state, sessions[0], &d),
        context(&state, sessions[1], &d),
    );
    let call = async |tool: &str, args: Value, from: &GatewayToolContext| {
        d.dispatch(tool, args, from, "gateway")
            .await
            .map(|done| done.result)
    };
    let open = |send_id: &str, more: Value| {
        let mut args = json!({
            "action":"discussion_open", "title":"Parser", "send_id":send_id,
            "body":"@research which others are there?"
        });
        args.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        args
    };
    for (more, says) in [
        (json!({"mention":["research"]}), "request_work"),
        (json!({"ask":["@research"]}), "request_work"),
        (
            json!({"request_work":[{"to":"checker", "task":"Look"}]}),
            "research",
        ),
    ] {
        let refused = call(WORKFLOW_CONTROL, open("refused", more), &writer)
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains(says), "{refused}");
    }
    for request_work in [
        json!("research"),
        json!([{"to":"research"}]),
        json!([{"to":"research", "task":" "}]),
    ] {
        assert!(
            call(
                WORKFLOW_CONTROL,
                open("malformed", json!({"request_work":request_work})),
                &writer
            )
            .await
            .is_err()
        );
    }
    // Its name in the words of a post starts nothing.
    call(WORKFLOW_CONTROL, open("named", json!({})), &writer)
        .await
        .unwrap();
    let events = async || store.list_pending_workflow_run_events(run).await.unwrap();
    assert!(events().await.is_empty());

    let asked = call(
        WORKFLOW_CONTROL,
        open(
            "asked",
            json!({"request_work":[{"to":"@Research", "task":"Compare three"}]}),
        ),
        &writer,
    )
    .await
    .unwrap();
    assert_eq!(events().await.len(), 1);
    assert_eq!(asked["recipients"][0]["address"], "research");
    assert_eq!(asked["recipients"][0]["status"], "waiting");

    let board = store.board_snapshot(run).await.unwrap();
    let research = board
        .directory
        .members
        .iter()
        .find(|m| m.address == "research")
        .unwrap()
        .id;
    let request: Uuid = serde_json::from_value(asked["post_id"].clone()).unwrap();
    store
        .reply_as_specialist(
            swage_storage::NewBoardPost {
                run_id: run,
                journal_entry_id: None,
                author_id: research,
                source: swage_protocol::client::workflow::WorkflowRunEventSource {
                    surface: "script".into(),
                    session_id: None,
                    turn_id: None,
                    agent_id: None,
                    agent_display_name: None,
                },
                request: swage_protocol::client::workflow::board::BoardPostRequest {
                    request_id: Uuid::new_v4(),
                    destination:
                        swage_protocol::client::workflow::board::BoardDestination::Discussion {
                            discussion_id: request,
                        },
                    body: "Two are worth a look.".into(),
                    addressed: vec![],
                    reply_to: Some(request),
                    answers: Some(request),
                },
            },
            swage_storage::SpecialistOutcome::Answered {
                findings: Some("# Sources".into()),
            },
        )
        .await
        .unwrap()
        .unwrap();

    // The colleague asked for nothing, and finds the work already done.
    let read = call(
        WORKFLOW_INSPECT,
        json!({"view":"discussions", "discussion_id":request}),
        &checker,
    )
    .await
    .unwrap();
    let requested = &read["posts"][0]["requests_work"][0];
    assert_eq!(requested["address"], "research");
    assert_eq!(requested["task"], "Compare three");
    assert_eq!(requested["status"], "answered");
    let answer = &read["posts"][1];
    assert_eq!(requested["answer_post_id"], answer["post_id"]);
    assert_eq!(answer["findings_chars"], 9);
    assert!(answer["findings"].is_null());
    let whole = call(
        WORKFLOW_INSPECT,
        json!({"view":"discussions", "post_id":answer["post_id"]}),
        &checker,
    )
    .await
    .unwrap();
    assert_eq!(whole["post"]["findings"], "# Sources");
    let messages = call(WORKFLOW_INSPECT, json!({"view":"messages"}), &writer)
        .await
        .unwrap();
    assert_eq!(messages["asked"][0]["recipients"][0]["status"], "answered");
}

/// A discussion a worker follows can be longer than a turn has room for. A
/// question put to the worker after it still arrives whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_arrives_whole_behind_a_long_followed_post() {
    use crate::workflow::{BoardAccess, BoardCaller, board_posts};
    use swage_protocol::client::workflow::board::{
        BoardDestination, BoardPostRequest, BoardTarget,
    };

    let (state, person) = sqlite_state_with_session().await;
    let store = state.storage.as_ref();
    let topic = store.get_session(person).await.unwrap().unwrap().topic_id;
    let (run, writer) = team(&state, topic).await;
    let d = member_tools();
    let opening = d
        .dispatch(
            WORKFLOW_CONTROL,
            open(),
            &context(&state, writer, &d),
            "gateway",
        )
        .await
        .unwrap()
        .result;
    let operator = BoardAccess::resolve(store, run, BoardCaller::Operator)
        .await
        .unwrap();
    let member_id = operator
        .directory()
        .members
        .iter()
        .find(|m| m.address == "writer")
        .unwrap()
        .id;
    let long = "detail ".repeat(5000);
    let question = "Which ink did the printer confirm?";
    for (destination, body, addressed) in [
        (
            BoardDestination::Discussion {
                discussion_id: serde_json::from_value(opening["discussion_id"].clone()).unwrap(),
            },
            long.as_str(),
            vec![],
        ),
        (
            BoardDestination::Direct,
            question,
            vec![BoardTarget::Question { member_id }],
        ),
    ] {
        operator
            .send(
                &state,
                BoardPostRequest {
                    request_id: Uuid::new_v4(),
                    destination,
                    body: body.into(),
                    addressed,
                    answers: None,
                    reply_to: None,
                },
                vec![],
            )
            .await
            .unwrap();
    }
    let turn = board_posts(&state, writer, Some(&d))
        .await
        .unwrap()
        .waiting
        .unwrap();
    assert!(turn.contains(question));
    assert!(turn.contains("detail detail") && !turn.contains(&long));
}

/// Whatever a worker repeats of a private message in its reply, an agent
/// that was no part of the exchange reads only that a reply is withheld, by
/// every way there is to read a run. Other replies stay readable, and so does
/// the exchange to a worker that was in it.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_that_repeats_a_private_message_is_kept_from_agents_outside_it() {
    const REPEATED: &str = "the embargo lifts on Friday";
    let (state, person) = sqlite_state_with_session().await;
    let store = state.storage.as_ref();
    let topic = store.get_session(person).await.unwrap().unwrap().topic_id;
    let (run, sessions) = team_of(&state, topic, &["writer", "checker", "printer"]).await;
    let journal = store.list_workflow_journal(run).await.unwrap();
    let calls: Vec<_> = journal
        .iter()
        .filter(|entry| entry.kind == "agent_call")
        .cloned()
        .collect();
    let reply = async |call: Uuid, said: &str| {
        let result = json!({
            "output": said,
            "usage": {"availability":"known","input_tokens":1,"output_tokens":1}
        });
        store
            .complete_workflow_journal_entry(call, result)
            .await
            .unwrap();
    };
    let request = calls[0].request.clone();
    let before = store
        .create_workflow_journal_intent(swage_storage::NewWorkflowJournalIntent {
            run_id: run,
            seq: 20,
            kind: "agent_call".into(),
            args_hash: swage_workflow::journal_args_hash(&request),
            request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .unwrap()
        .id;
    reply(before, "The first draft is done.").await;

    let d = member_tools();
    let writer = context(&state, sessions[0], &d);
    d.dispatch(
        WORKFLOW_CONTROL,
        json!({
            "action":"message_member", "to":"checker", "send_id":"embargo",
            "body":format!("Tell nobody, but {REPEATED}.")
        }),
        &writer,
        "gateway",
    )
    .await
    .unwrap();
    let told = format!("The writer told me that {REPEATED}.");
    reply(calls[0].id, &told).await;
    reply(calls[2].id, "The plates are ready.").await;

    let anywhere = dispatcher(&["workflow"]);
    let here = dispatcher(&["workflow_run_status", "workflow_run_account"]);
    let observer = store
        .create_session(fixtures::new_session(topic))
        .await
        .unwrap()
        .id;
    let read = async |tools: &Arc<ToolDispatcher>, session: Uuid, name: &str, args: Value| {
        tools
            .dispatch(name, args, &context(&state, session, tools), "gateway")
            .await
            .unwrap()
            .result
    };
    let detail = json!({"operation":"get_workflow_run","path":{"id":run}});
    let entry = |view: &Value, id: Uuid| {
        let entries = view["journal"].as_array().unwrap();
        entries
            .iter()
            .find(|entry| entry["id"] == json!(id))
            .unwrap()
            .clone()
    };

    let journal = read(&anywhere, observer, "workflow", detail.clone()).await;
    let withheld = entry(&journal, calls[0].id);
    assert_eq!(withheld["private_exchange"], "reply_withheld");
    assert!(withheld["result"]["output"].is_null());
    assert_eq!(withheld["status"], "completed");
    for (id, said) in [
        (before, "The first draft is done."),
        (calls[2].id, "The plates are ready."),
    ] {
        let open = entry(&journal, id);
        assert_eq!(open["result"]["output"], said);
        assert!(open.get("private_exchange").is_none());
    }
    // The checker was told it, and is still at work.
    let correspondent = read(&anywhere, sessions[1], "workflow", detail).await;
    assert_eq!(entry(&correspondent, calls[0].id)["result"]["output"], told);

    let going = [
        journal,
        read(
            &anywhere,
            observer,
            WORKFLOW_INSPECT,
            json!({"view":"journal","any_topic":true,"run_id":run}),
        )
        .await,
        read(
            &here,
            observer,
            WORKFLOW_INSPECT,
            json!({"run_id":run,"worker_id":calls[0].id}),
        )
        .await,
        read(
            &here,
            observer,
            "workflow_run_status",
            json!({"run_id":run,"worker_id":calls[0].id}),
        )
        .await,
        read(
            &here,
            observer,
            WORKFLOW_INSPECT,
            json!({"view":"ending","run_id":run}),
        )
        .await,
    ];

    let recovered = |id: Uuid, seq: u64, output: &str| json!({"journal_entry_id":id, "seq":seq, "output":output});
    store
        .set_workflow_run_terminal_account(
            run,
            json!({
                "ending": {"ending":"cancelled"},
                "workers": {"done":[], "failed":[], "cut_short":[], "unsettled":[]},
                "partial_results": {
                    "reason": "the run was cancelled before returning",
                    "results": [
                        recovered(calls[0].id, calls[0].seq, &told),
                        recovered(calls[2].id, calls[2].seq, "The plates are ready."),
                    ]
                },
                "settled_at": "2026-12-31T00:00:00Z"
            }),
        )
        .await
        .unwrap();
    let listing = json!({"operation":"list_workflow_runs","path":{"id":topic}});
    let ended = [
        read(
            &anywhere,
            observer,
            WORKFLOW_INSPECT,
            json!({"view":"ending","any_topic":true,"run_id":run}),
        )
        .await,
        read(
            &here,
            observer,
            "workflow_run_account",
            json!({"run_id":run}),
        )
        .await,
        read(&anywhere, observer, "workflow", listing).await,
    ];
    for view in &ended {
        assert!(view.to_string().contains("The plates are ready."), "{view}");
    }
    for view in going.iter().chain(&ended) {
        assert!(view.to_string().contains("reply_withheld"), "{view}");
        assert!(!view.to_string().contains(REPEATED), "{view}");
    }
}

/// The person reads what was written to them and by them. What two workers
/// said between themselves is marked, wherever a reply may repeat it, and the
/// reply is there to open.
#[tokio::test(flavor = "multi_thread")]
async fn the_person_is_warned_of_a_reply_only_where_an_exchange_left_them_out() {
    let (state, person) = sqlite_state_with_session().await;
    let store = state.storage.as_ref();
    let topic = store.get_session(person).await.unwrap().unwrap().topic_id;
    let (run, sessions) = team_of(&state, topic, &["writer", "checker", "printer"]).await;
    let d = member_tools();
    for (from, to) in [(0, "checker"), (2, "operator")] {
        d.dispatch(
            WORKFLOW_CONTROL,
            json!({"action":"message_member", "to":to, "body":"Hold page four.", "send_id":to}),
            &context(&state, sessions[from], &d),
            "gateway",
        )
        .await
        .unwrap();
    }
    let calls: Vec<_> = store
        .list_workflow_journal(run)
        .await
        .unwrap()
        .into_iter()
        .filter(|entry| entry.kind == "agent_call")
        .collect();
    for call in &calls {
        let result = json!({
            "output": "I was asked to hold page four.",
            "usage": {"availability":"known","input_tokens":1,"output_tokens":1}
        });
        store
            .complete_workflow_journal_entry(call.id, result)
            .await
            .unwrap();
    }
    let page =
        crate::workflow::get_run(axum::extract::State(state.clone()), crate::error::Path(run))
            .await
            .unwrap()
            .0;
    let page = serde_json::to_value(page).unwrap();
    let marks: Vec<_> = page["journal"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["kind"] == "agent_call")
        .map(|entry| {
            assert_eq!(entry["result"]["output"], "I was asked to hold page four.");
            entry["private_exchange"].as_str()
        })
        .collect();
    assert_eq!(
        marks,
        [Some("reply_may_repeat"), Some("reply_may_repeat"), None]
    );
}

/// Somebody a worker wrote to in private reads what it replies next. Once it
/// has also written to somebody else, neither of them reads what follows,
/// and only the worker that gave it does. Nobody is at work on the board once
/// the run is over, so its recovered replies are kept from them all.
#[tokio::test(flavor = "multi_thread")]
async fn a_correspondent_loses_the_replies_after_an_exchange_with_somebody_else() {
    let (state, person) = sqlite_state_with_session().await;
    let store = state.storage.as_ref();
    let topic = store.get_session(person).await.unwrap().unwrap().topic_id;
    let (run, sessions) = team_of(&state, topic, &["writer", "checker", "printer"]).await;
    let journal = store.list_workflow_journal(run).await.unwrap();
    // The writer's session works on the call its board knows, so that one
    // stays open until both messages are sent.
    let second = journal
        .iter()
        .find(|entry| entry.kind == "agent_call")
        .unwrap();
    let first = store
        .create_workflow_journal_intent(swage_storage::NewWorkflowJournalIntent {
            run_id: run,
            seq: 20,
            kind: "agent_call".into(),
            args_hash: swage_workflow::journal_args_hash(&second.request),
            request: second.request.clone(),
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .unwrap();
    let members = member_tools();
    for (call, to, said) in [
        (first.id, "checker", "Checker, page four is late."),
        (second.id, "printer", "Printer, page four is here."),
    ] {
        members
            .dispatch(
                WORKFLOW_CONTROL,
                json!({"action":"message_member", "to":to, "send_id":to, "body":said}),
                &context(&state, sessions[0], &members),
                "gateway",
            )
            .await
            .unwrap();
        let result = json!({
            "output": said,
            "usage": {"availability":"known","input_tokens":1,"output_tokens":1}
        });
        store
            .complete_workflow_journal_entry(call, result)
            .await
            .unwrap();
    }
    // The writer's next turn is a call of its own.
    let next = store
        .create_workflow_journal_intent(swage_storage::NewWorkflowJournalIntent {
            run_id: run,
            seq: 21,
            kind: "agent_call".into(),
            args_hash: swage_workflow::journal_args_hash(&second.request),
            request: second.request.clone(),
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .unwrap();
    store
        .set_session_metadata_key(sessions[0], "agent_call_scope", json!(next.id))
        .await
        .unwrap();

    let tools = dispatcher(&["workflow_run_status", "workflow_run_account"]);
    let ending = async |session: Uuid| {
        tools
            .dispatch(
                WORKFLOW_INSPECT,
                json!({"view":"ending", "run_id":run}),
                &context(&state, session, &tools),
                "gateway",
            )
            .await
            .unwrap()
            .result
    };
    let seen = |replies: &Value, id: &str, output: fn(&Value) -> &Value| {
        [first.id, second.id].map(|reply| {
            let replies = replies.as_array().unwrap();
            let reply = replies
                .iter()
                .find(|entry| entry[id] == json!(reply))
                .unwrap();
            match output(reply).as_str() {
                Some(said) => said.to_owned(),
                None => reply["private_exchange"].as_str().unwrap().to_owned(),
            }
        })
    };
    let checker = ["Checker, page four is late.", "reply_withheld"];
    let printer = ["reply_withheld", "reply_withheld"];
    let writer = [checker[0], "Printer, page four is here."];
    let readers = [
        (sessions[0], writer),
        (sessions[1], checker),
        (sessions[2], printer),
    ];
    // A run that stopped with the gateway can still go on, and its workers
    // with it.
    for stop in [false, true] {
        if stop {
            store
                .record_gateway_interruption(chrono::Utc::now())
                .await
                .unwrap();
        }
        for (session, expected) in readers {
            let going = ending(session).await;
            let read = seen(&going["workers"], "id", |entry| &entry["result"]["output"]);
            assert_eq!(read, expected, "stopped: {stop}");
        }
    }

    // It is over once its script is found missing, though its workers' last
    // calls were never settled.
    let recovered = [(&first, writer[0]), (second, writer[1])]
        .map(|(call, said)| json!({"journal_entry_id":call.id, "seq":call.seq, "output":said}));
    store
        .set_workflow_run_terminal_account(
            run,
            json!({
                "ending": {"ending":"interrupted_without_resume", "reason":"script gone"},
                "workers": {"done":[], "failed":[], "cut_short":[], "unsettled":[]},
                "partial_results": {"reason": "the run was interrupted", "results": recovered},
                "settled_at": "2026-12-31T00:00:00Z"
            }),
        )
        .await
        .unwrap();
    let journal = store.list_workflow_journal(run).await.unwrap();
    assert!(
        journal
            .iter()
            .any(|entry| entry.id == next.id && entry.status == "started")
    );
    for (session, _) in readers {
        let ended = ending(session).await;
        let results = &ended["partial_results"]["results"];
        let read = seen(results, "journal_entry_id", |result| &result["output"]);
        assert_eq!(read, ["reply_withheld"; 2]);
        let record = tools
            .dispatch(
                WORKFLOW_INSPECT,
                json!({"run_id":run, "worker_id":first.id}),
                &context(&state, session, &tools),
                "gateway",
            )
            .await
            .unwrap()
            .result;
        assert!(record.to_string().contains("reply_withheld"), "{record}");
        assert!(!record.to_string().contains(writer[0]), "{record}");
    }
}
