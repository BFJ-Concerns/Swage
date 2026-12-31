//! Posts of a workflow's board reaching a worker whose turn a program runs.
use super::*;
use swage_protocol::client::workflow::WorkflowRunEventSource;
use swage_protocol::client::workflow::board::{
    AddressedTurns, BoardDeliveryState, BoardDestination, BoardDirectory, BoardMember, BoardPost,
    BoardPostRequest, BoardRole, BoardTarget,
};
use swage_storage::{
    ContextSnapshotStore, NewBoardPost, NewSession, NewThread, NewWorkflowJournalIntent,
    SessionOrigin, SessionStore, SqliteStorage, ThreadStore, TopicStore, WorkflowStore,
};

/// A run with the person and one worker on its board, the worker at work.
#[derive(Clone)]
struct Team {
    storage: Arc<SqliteStorage>,
    run: Uuid,
    person: Uuid,
    writer: Uuid,
}

fn member(id: Uuid, address: &str, role: BoardRole) -> BoardMember {
    BoardMember {
        id,
        address: address.into(),
        responsibility: "Prepare the page".into(),
        role,
        available: true,
        cannot_post: false,
        at_work: false,
    }
}

impl Team {
    async fn with(program: Program) -> (Self, Session<SqliteStorage>) {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap().id;
        let run = storage
            .create_workflow_run(swage_storage::fixtures::new_workflow_run(topic))
            .await
            .unwrap()
            .id;
        let entry = async |seq, kind: &str, request| {
            storage
                .create_workflow_journal_intent(NewWorkflowJournalIntent {
                    run_id: run,
                    seq,
                    kind: kind.into(),
                    args_hash: kind.into(),
                    request,
                    effect_kind: None,
                    idempotency_key: None,
                    target_kind: None,
                })
                .await
                .unwrap()
                .id
        };
        let worker_id = entry(1, "worker", json!({"action": "open"})).await;
        let call = entry(2, "agent_call", json!({"worker": worker_id})).await;
        let opening = entry(3, "board", json!({"action": "open"})).await;
        let (person, writer) = (Uuid::new_v4(), Uuid::new_v4());
        storage
            .open_workflow_board(
                opening,
                BoardDirectory {
                    run_id: run,
                    addressed_turns: AddressedTurns::NextTurn,
                    members: vec![
                        member(person, "operator", BoardRole::Operator),
                        member(writer, "writer", BoardRole::Worker { worker_id }),
                    ],
                },
            )
            .await
            .unwrap();
        let mut session = Session::on(program, storage.clone()).await;
        session.session_id = storage
            .create_session(NewSession {
                topic_id: topic,
                agent_id: "gateway".into(),
                origin: SessionOrigin::WorkflowWorker { run_id: run },
                metadata: Some(json!({"agent_call_scope": call})),
                active_workspace_attachment_id: None,
            })
            .await
            .unwrap()
            .id;
        session.thread_id = ThreadStore::create(
            storage.as_ref(),
            NewThread {
                session_id: session.session_id,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap()
        .id;
        session.inputs = Some(Arc::new(crate::workflow::Arrivals::new(
            &session.state,
            run,
            crate::workflow::BoardTools::default(),
        )));
        let team = Self {
            storage,
            run,
            person,
            writer,
        };
        (team, session)
    }

    async fn post(&self, body: &str) -> BoardPost {
        self.storage
            .send_board_post(
                NewBoardPost {
                    run_id: self.run,
                    journal_entry_id: None,
                    author_id: self.person,
                    source: WorkflowRunEventSource {
                        surface: "operator".into(),
                        session_id: None,
                        turn_id: None,
                        agent_id: None,
                        agent_display_name: None,
                    },
                    request: BoardPostRequest {
                        request_id: Uuid::new_v4(),
                        destination: BoardDestination::Direct,
                        body: body.into(),
                        addressed: vec![BoardTarget::Mention {
                            member_id: self.writer,
                        }],
                        reply_to: None,
                        answers: None,
                    },
                },
                vec![],
            )
            .await
            .unwrap()
            .unwrap()
            .receipt
            .post
    }

    async fn check_transcript(&self, ran: &Ran, unconfirmed: bool) {
        use swage_protocol::client::conversation::MessagePart;
        let posts = crate::workflow::joined_posts(self.storage.as_ref(), &[ran.turn_id])
            .await
            .unwrap();
        assert_eq!(posts.len(), 1);
        let MessagePart::BoardPost {
            unconfirmed: warning,
            ..
        } = &posts[0].transcript
        else {
            panic!("expected the post in the transcript");
        };
        assert_eq!(*warning, unconfirmed);
    }

    /// What became of the only post, once the turn's record is stored.
    async fn delivery(&self, ran: &Ran) -> BoardDeliveryState {
        let report = json!({"provider_attempts": attempts(&ran.events)});
        self.storage
            .store_snapshot(ran.turn_id, &report.to_string())
            .await
            .unwrap();
        let mut board = self.storage.board_snapshot(self.run).await.unwrap();
        board.deliveries.remove(0).delivery
    }
}

fn whole_in(ran: &Ran, delivery: &BoardDeliveryState, during_the_turn: bool) -> bool {
    matches!(
        delivery,
        BoardDeliveryState::Sent { turn_id, notice_only: false, joined, .. }
            if *turn_id == ran.turn_id && *joined == during_the_turn
    )
}

/// A result handed to a program is read once its model goes on from it. A
/// program that stops first has read nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_board_read_counts_once_the_programs_model_goes_on_from_it() {
    #[derive(Clone, Copy)]
    enum After {
        Text,
        Tool,
        Sibling,
        Stop,
    }
    for after in [After::Text, After::Tool, After::Sibling, After::Stop] {
        let (team, mut session) = Team::with(Program::ClaudeCode).await;
        // Only the read can bring this post.
        session.inputs = None;
        let post = team.post("Use wide gutters.").await;
        let read = json!({
            "run_id": team.run, "posts": [{
                "post_id": post.id, "seq": post.seq, "body": "Use wide gutters.",
            }]
        });
        let ran = session
            .run(
                vec![system("Be brief."), user("Continue.")],
                "Continue.",
                [part(move |mut stage: Stage| async move {
                    stage.say(claude_opens("conv-board")).await;
                    if matches!(after, After::Sibling) {
                        claude_begins(&mut stage, "m0", "Looking.").await;
                    } else {
                        claude_says(&mut stage, "m0", "Looking.").await;
                    }
                    let config: Value =
                        serde_json::from_str(&stage.argument_file("--mcp-config")).unwrap();
                    let server = &config["mcpServers"]["session"];
                    let called = over_the_link(
                        server["url"].as_str().unwrap(),
                        server["headers"]["Authorization"].as_str().unwrap(),
                        "tools/call",
                        json!({
                            "name": "note", "arguments": read,
                            "_meta": { "claudecode/toolUseId": "toolu_board" },
                        }),
                    )
                    .await;
                    assert_eq!(called["isError"], false);
                    match after {
                        After::Text => {
                            claude_says(&mut stage, "m1", "Read the board post.").await;
                            stage.say(claude_done()).await;
                        }
                        After::Tool | After::Sibling => {
                            // A second block of the first response cannot
                            // have seen the result. A new response can.
                            if matches!(after, After::Tool) {
                                stage.say(claude_starts("m1")).await;
                            }
                            stage
                                .say(json!({"type":"stream_event","event":{
                                    "type":"content_block_start","index":1,
                                    "content_block":{"type":"tool_use","id":"toolu_next",
                                        "name":"mcp__session__note","input":{}}
                                }}))
                                .await;
                        }
                        After::Stop => {}
                    }
                })],
            )
            .await;
        assert_eq!(ran.result.is_ok(), matches!(after, After::Text));
        let delivery = team.delivery(&ran).await;
        if matches!(after, After::Text | After::Tool) {
            assert!(whole_in(&ran, &delivery, false), "{delivery:?}");
        } else {
            assert!(
                matches!(delivery, BoardDeliveryState::Waiting),
                "{delivery:?}"
            );
        }
    }
}

/// Claude Code names the messages each of its model's requests carries.
#[tokio::test(flavor = "multi_thread")]
async fn a_post_joins_the_request_claude_code_says_it_went_into() {
    let (team, session) = Team::with(Program::ClaudeCode).await;
    let sender = team.clone();
    let ran = session
        .run(
            vec![user("Draft the page.")],
            "Draft the page.",
            [part(move |mut stage| async move {
                let first = stage.hear().await.unwrap();
                let mut init = claude_opens("one");
                init["claude_code_version"] = json!("2.1.358");
                stage.say(init).await;
                let requesting = |ids: &[&Value]| {
                    json!({"type":"system","subtype":"status","status":"requesting","user_message_uuids":ids})
                };
                stage.say(requesting(&[&first["uuid"]])).await;
                let post = sender.post("Use wide gutters.").await;
                let arrived = stage.hear().await.unwrap();
                let text = arrived["message"]["content"].as_str().unwrap();
                assert!(text.contains("Use wide gutters.") && text.contains(&post.id.to_string()));
                let waiting = sender.storage.board_snapshot(sender.run).await.unwrap();
                assert!(matches!(
                    waiting.deliveries[0].delivery,
                    BoardDeliveryState::Waiting
                ));
                stage
                    .say(requesting(&[&first["uuid"], &arrived["uuid"]]))
                    .await;
                claude_says(&mut stage, "second", "Wide gutters it is.").await;
                stage.say(claude_done()).await;
                // Once is enough, however long it goes on.
                assert!(stage.hear().await.is_none());
            })],
        )
        .await;
    assert_eq!(ran.reply(), "Wide gutters it is.");
    let delivery = team.delivery(&ran).await;
    assert!(whole_in(&ran, &delivery, true), "{delivery:?}");
    team.check_transcript(&ran, false).await;
}

/// Antigravity never says which request took a prompt. Even after its
/// model speaks, the board can only report the handover.
#[tokio::test(flavor = "multi_thread")]
async fn a_post_handed_to_antigravity_is_unconfirmed_even_when_its_model_says_more() {
    for says_more in [true, false] {
        let (team, mut session) = Team::with(Program::Antigravity).await;
        session.stops_once_shown = (!says_more).then_some("Before");
        let sender = team.clone();
        let ran = session
            .run(
                vec![user("Draft the page.")],
                "Draft the page.",
                [part(move |mut stage| async move {
                    let (first, _) = antigravity_opens(&mut stage).await;
                    sender.post("Use wide gutters.").await;
                    let prompt = stage.hear().await.unwrap();
                    let text = prompt["params"]["prompt"][0]["text"].as_str().unwrap();
                    assert!(text.contains("Use wide gutters."));
                    if !says_more {
                        // Of the work it was already on.
                        antigravity_text(&mut stage, "Before").await;
                    } else {
                        antigravity_ends(&mut stage, &first, "Drafting. ").await;
                        antigravity_ends(&mut stage, &prompt, "Wide gutters it is.").await;
                    }
                    assert!(stage.hear().await.is_none());
                })],
            )
            .await;
        assert_eq!(ran.result.is_ok(), says_more);
        let delivery = team.delivery(&ran).await;
        if says_more {
            assert!(
                matches!(&delivery, BoardDeliveryState::Unconfirmed { via, .. } if via == "Antigravity"),
                "{delivery:?}"
            );
            team.check_transcript(&ran, true).await;
            // A later board read in this turn can confirm the post, but
            // says nothing about when the earlier prompt was seen.
            let board = team.storage.board_snapshot(team.run).await.unwrap();
            let post = &board.posts[0];
            let read =
                json!({"run_id":team.run, "post":{"post_id":post.id, "body":post.post.body}});
            let report = json!({"provider_attempts":[{
                "id":"later", "round":2, "outcome":"succeeded",
                "request":{"tool_results":[{"read":true, "output":read}]}
            }]});
            team.storage
                .store_snapshot(ran.turn_id, &report.to_string())
                .await
                .unwrap();
            let board = team.storage.board_snapshot(team.run).await.unwrap();
            assert!(whole_in(&ran, &board.deliveries[0].delivery, true));
            team.check_transcript(&ran, true).await;
        } else {
            assert!(
                matches!(delivery, BoardDeliveryState::Waiting),
                "{delivery:?}"
            );
        }
    }
}

async fn antigravity_text(stage: &mut Stage, text: &str) {
    stage
        .say(json!({"method":"session/update","params":{"update":{
            "sessionUpdate":"agent_message_chunk","content":{"text":text}
        }}}))
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_later_call_can_show_antigravity_read_the_board_before_failing() {
    for goes_on in [false, true] {
        let (team, mut session) = Team::with(Program::Antigravity).await;
        session.inputs = None;
        let post = team.post("Use wide gutters.").await;
        let read = json!({"run_id":team.run,"post":{"post_id":post.id,"body":post.post.body}});
        let ran = session
            .run(
                vec![user("Continue.")],
                "Continue.",
                [part(move |mut stage| async move {
                    let (_, opening) = antigravity_opens(&mut stage).await;
                    let note = |id: &str, args: &Value| {
                        json!({
                            "toolCallId": id, "name":"call_mcp_tool","kind":"other",
                            "rawInput":{"ServerName":"session","ToolName":"note","Arguments":args}
                        })
                    };
                    assert!(leave_for(&mut stage, note("read", &read)).await);
                    let server = &opening["mcpServers"][0];
                    let called = over_the_link(
                        server["url"].as_str().unwrap(),
                        server["headers"][0]["value"].as_str().unwrap(),
                        "tools/call",
                        json!({"name":"note","arguments":read}),
                    )
                    .await;
                    assert_eq!(called["isError"], false);
                    if goes_on {
                        assert!(
                            leave_for(
                                &mut stage,
                                note("next", &json!({"text":"Check the margins"}))
                            )
                            .await
                        );
                    }
                })],
            )
            .await;
        assert!(ran.result.is_err());
        let delivery = team.delivery(&ran).await;
        if goes_on {
            assert!(whole_in(&ran, &delivery, false), "{delivery:?}");
        } else {
            assert!(
                matches!(delivery, BoardDeliveryState::Waiting),
                "{delivery:?}"
            );
        }
    }
}
