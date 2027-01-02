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
pub(in crate::installed_program) struct Team {
    pub(in crate::installed_program) storage: Arc<SqliteStorage>,
    pub(in crate::installed_program) run: Uuid,
    session: Uuid,
    thread: Uuid,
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
        at_work: None,
    }
}

impl Team {
    /// The team, and the session its worker works in.
    pub(in crate::installed_program) async fn new() -> (Self, Uuid) {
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
        let session = storage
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
        let thread = ThreadStore::create(
            storage.as_ref(),
            NewThread {
                session_id: session,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap()
        .id;
        let team = Self {
            storage,
            run,
            session,
            thread,
            person,
            writer,
        };
        (team, session)
    }

    async fn with(program: Program) -> (Self, Session<SqliteStorage>) {
        let (team, _) = Self::new().await;
        let mut session = Session::on(program, team.storage.clone()).await;
        (session.session_id, session.thread_id) = (team.session, team.thread);
        session.inputs = Some(team.arrivals(&session.state));
        (team, session)
    }

    /// What brings the worker its posts as it works.
    pub(in crate::installed_program) fn arrivals(
        &self,
        state: &AppState,
    ) -> Arc<dyn swage_agent::request_input::RequestInputs> {
        let tools = crate::workflow::BoardTools::default();
        Arc::new(crate::workflow::Arrivals::new(state, self.run, tools))
    }

    pub(in crate::installed_program) async fn post(&self, body: &str) -> BoardPost {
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
        self.delivery_after(ran.turn_id, &ran.events).await
    }

    pub(in crate::installed_program) async fn delivery_after(
        &self,
        turn: Uuid,
        events: &[AgentEvent],
    ) -> BoardDeliveryState {
        let report = json!({"provider_attempts": attempts(events)});
        self.storage
            .store_snapshot(turn, &report.to_string())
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
                matches!(delivery, BoardDeliveryState::Waiting { .. }),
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
                    BoardDeliveryState::Waiting { .. }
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
                matches!(delivery, BoardDeliveryState::Waiting { .. }),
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

/// Antigravity can run one call of a response to its end before it asks for the
/// next. It counts each response as that ends, before the calls in it, so only
/// a call after another count shows that its model went on from a result.
#[tokio::test(flavor = "multi_thread")]
async fn a_later_call_can_show_antigravity_read_the_board_before_failing() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Next {
        Nothing,
        Sibling,
        LaterCall,
    }
    for next in [Next::Nothing, Next::Sibling, Next::LaterCall] {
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
                    let counted = |tokens: u32| {
                        json!({"method":"session/update","params":{"update":{
                            "sessionUpdate":"usage_update",
                            "_meta":{"antigravity":{"turnUsage":{
                                "inputTokens":tokens,"outputTokens":tokens
                            }}}
                        }}})
                    };
                    stage.say(counted(10)).await;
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
                    if next == Next::LaterCall {
                        stage.say(counted(20)).await;
                    }
                    if next != Next::Nothing {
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
        if next == Next::LaterCall {
            assert!(whole_in(&ran, &delivery, false), "{delivery:?}");
        } else {
            assert!(
                matches!(delivery, BoardDeliveryState::Waiting { .. }),
                "{next:?}: {delivery:?}"
            );
        }
    }
}

/// What the program hears once its opening prompt is in a request, so that
/// it can be sent more, with the id that prompt goes by.
async fn claude_takes_messages(stage: &mut Stage) -> Value {
    let first = stage.hear().await.unwrap();
    let mut init = claude_opens("one");
    init["claude_code_version"] = json!("2.1.358");
    stage.say(init).await;
    stage.say(claude_requesting(&[&first["uuid"]])).await;
    first["uuid"].clone()
}

fn claude_requesting(ids: &[&Value]) -> Value {
    json!({"type":"system","subtype":"status","status":"requesting","user_message_uuids":ids})
}

/// The next message the program is sent, which is the post.
async fn claude_hears(stage: &mut Stage, body: &str) -> Value {
    let arrived = stage.hear().await.expect("the post is sent");
    let text = arrived["message"]["content"].as_str().unwrap();
    assert!(text.contains(body), "{text}");
    arrived["uuid"].clone()
}

async fn claude_calls(stage: &mut Stage, tool: &str) {
    stage
        .say(json!({"type":"stream_event","event":{
            "type":"content_block_start","index":1,
            "content_block":{"type":"tool_use","id":"toolu_next",
                "name":format!("mcp__session__{tool}"),"input":{}}
        }}))
        .await;
}

/// Call one of the session's tools for the turn's own model, and wait no
/// longer than `patience` for what it gives.
async fn claude_call_over_the_link(
    stage: &Stage,
    tool: &str,
    arguments: &Value,
    patience: Duration,
) -> bool {
    let config: Value = serde_json::from_str(&stage.argument_file("--mcp-config")).unwrap();
    let server = &config["mcpServers"]["session"];
    let call = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": tool, "arguments": arguments,
            "_meta": { "claudecode/toolUseId": "toolu_next" },
        },
    });
    // A turn that is stopped gives no answer worth reading.
    let called = reqwest::Client::new()
        .post(server["url"].as_str().unwrap())
        .header(
            "Authorization",
            server["headers"]["Authorization"].as_str().unwrap(),
        )
        .json(&call)
        .send();
    tokio::time::timeout(patience, called).await.is_ok()
}

/// A worker cut off with a post in its request has read it where its model
/// said something the turn keeps, or called a tool, whatever became of the
/// call. To have been sent it shows nothing, and no more do words that a
/// plugin was still to go over, which are dropped with the request.
#[tokio::test(flavor = "multi_thread")]
async fn a_post_counts_once_claude_code_s_model_has_answered_it() {
    #[derive(Clone, Copy, Debug)]
    enum Answer {
        Nothing,
        Words,
        WordsHeld,
        Call,
        CallAwaitingYes,
    }
    for (answer, read) in [
        (Answer::Nothing, false),
        (Answer::Words, true),
        (Answer::WordsHeld, false),
        (Answer::Call, true),
        (Answer::CallAwaitingYes, true),
    ] {
        let (team, mut session) = Team::with(Program::ClaudeCode).await;
        session.stops_once_shown = Some("Wide");
        session.stops_at_an_open_question = true;
        if matches!(answer, Answer::WordsHeld) {
            session.steps = Some(Arc::default());
        }
        let sender = team.clone();
        let ran = session
            .run(
                vec![user("Draft the page.")],
                "Draft the page.",
                [part(move |mut stage| async move {
                    let first = claude_takes_messages(&mut stage).await;
                    // Words and a call of an earlier answer say nothing of
                    // what came after them.
                    claude_says(&mut stage, "first", "Looking. ").await;
                    sender.post("Use wide gutters.").await;
                    let post = claude_hears(&mut stage, "Use wide gutters.").await;
                    stage.say(claude_requesting(&[&first, &post])).await;
                    match answer {
                        Answer::Nothing => stage.say(claude_starts("second")).await,
                        Answer::Words | Answer::WordsHeld => {
                            claude_begins(&mut stage, "second", "Wide").await;
                            if matches!(answer, Answer::Words) {
                                assert!(stage.hear().await.is_none());
                            }
                        }
                        Answer::Call => {
                            stage.say(claude_starts("second")).await;
                            claude_calls(&mut stage, "note").await;
                        }
                        Answer::CallAwaitingYes => {
                            stage.say(claude_starts("second")).await;
                            claude_calls(&mut stage, "shell").await;
                            let command = json!({"command": "make"});
                            let patience = Duration::from_secs(5);
                            claude_call_over_the_link(&stage, "shell", &command, patience).await;
                        }
                    }
                })],
            )
            .await;
        assert!(ran.result.is_err(), "{answer:?}");
        let delivery = team.delivery(&ran).await;
        if read {
            assert!(whole_in(&ran, &delivery, true), "{answer:?}: {delivery:?}");
        } else {
            assert!(
                matches!(delivery, BoardDeliveryState::Waiting { .. }),
                "{answer:?}: {delivery:?}"
            );
        }
    }
}

/// A plugin that goes over each reply can still drop the whole of one. A turn
/// stopped while it does keeps nothing of the reply, so the post is still to
/// be given, whether the program says which request took it or only that it
/// was handed it.
#[tokio::test(flavor = "multi_thread")]
async fn a_post_waits_until_the_steps_after_the_model_have_settled_its_reply() {
    for program in [Program::ClaudeCode, Program::Antigravity] {
        for stopped in [false, true] {
            let (team, mut session) = Team::with(program).await;
            session.steps = Some(Arc::new(Steps {
                never_ends: stopped.then(Arc::default),
                ..Default::default()
            }));
            let sender = team.clone();
            let ran = session
                .run(
                    vec![user("Draft the page.")],
                    "Draft the page.",
                    [part(move |mut stage| async move {
                        if matches!(program, Program::ClaudeCode) {
                            let first = claude_takes_messages(&mut stage).await;
                            sender.post("Use wide gutters.").await;
                            let post = claude_hears(&mut stage, "Use wide gutters.").await;
                            stage.say(claude_requesting(&[&first, &post])).await;
                            claude_says(&mut stage, "second", "Wide gutters it is.").await;
                            stage.say(claude_done()).await;
                        } else {
                            let (first, _) = antigravity_opens(&mut stage).await;
                            sender.post("Use wide gutters.").await;
                            let prompt = stage.hear().await.unwrap();
                            antigravity_ends(&mut stage, &first, "Drafting. ").await;
                            antigravity_ends(&mut stage, &prompt, "Wide gutters it is.").await;
                        }
                        assert!(stage.hear().await.is_none());
                    })],
                )
                .await;
            assert_eq!(ran.result.is_err(), stopped);
            let delivery = team.delivery(&ran).await;
            let settled = match program {
                Program::ClaudeCode => whole_in(&ran, &delivery, true),
                _ => matches!(&delivery, BoardDeliveryState::Unconfirmed { .. }),
            };
            assert_eq!(settled, !stopped, "{program:?}: {delivery:?}");
            if stopped {
                assert!(
                    matches!(delivery, BoardDeliveryState::Waiting { .. }),
                    "{program:?}: {delivery:?}"
                );
            }
        }
    }
}

/// Antigravity says nothing of which request took the post, but a call its
/// model makes after it answers it as its words would, also where the person
/// stops the turn rather than allow the call.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_stopped_at_its_question_answers_a_post_handed_to_antigravity() {
    let (team, mut session) = Team::with(Program::Antigravity).await;
    session.stops_at_an_open_question = true;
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
                // What it does from here on is in answer to the post.
                antigravity_ends(&mut stage, &first, "Drafting. ").await;
                stage
                    .say(json!({
                        "jsonrpc": "2.0", "id": "leave", "method": "session/request_permission",
                        "params": {
                            "sessionId": "conversation-1",
                            "options": [
                                { "optionId": "yes", "kind": "allow_once" },
                                { "optionId": "no", "kind": "reject_once" },
                            ],
                            "toolCall": {
                                "toolCallId": "make", "name": "call_mcp_tool", "kind": "other",
                                "rawInput": {
                                    "ServerName": "session", "ToolName": "shell",
                                    "Arguments": { "command": "make" },
                                },
                            },
                        },
                    }))
                    .await;
                while stage.hear().await.is_some() {}
            })],
        )
        .await;
    assert!(ran.result.is_err());
    assert_eq!(ran.questions(), ["shell"]);
    let delivery = team.delivery(&ran).await;
    assert!(
        matches!(&delivery, BoardDeliveryState::Unconfirmed { via, .. } if via == "Antigravity"),
        "{delivery:?}"
    );
    team.check_transcript(&ran, true).await;
}

/// Brings what `arrivals` does, but is still at the first when the program
/// finishes its round.
pub(super) struct PickedUpLate {
    arrivals: Arc<dyn swage_agent::request_input::RequestInputs>,
    picked_up: Arc<tokio::sync::Notify>,
    once: std::sync::atomic::AtomicBool,
}

impl PickedUpLate {
    /// With what tells that the first has been picked up.
    pub(super) fn of(
        arrivals: Arc<dyn swage_agent::request_input::RequestInputs>,
    ) -> (Arc<Self>, Arc<tokio::sync::Notify>) {
        let picked_up = Arc::new(tokio::sync::Notify::new());
        let late = Self {
            arrivals,
            picked_up: picked_up.clone(),
            once: Default::default(),
        };
        (Arc::new(late), picked_up)
    }
}

#[async_trait::async_trait]
impl swage_agent::request_input::RequestInputs for PickedUpLate {
    async fn pending(
        &self,
        execution: &swage_agent::context::TurnExecutionContext,
        round: usize,
        messages: &[ChatMessage],
    ) -> Result<Vec<swage_agent::request_input::Arrival>, AgentError> {
        self.arrivals.pending(execution, round, messages).await
    }

    async fn offered(
        &self,
        offers: Vec<swage_agent::request_input::InputOffer>,
    ) -> Result<(), AgentError> {
        if !self.once.swap(true, Ordering::Relaxed) {
            self.picked_up.notify_one();
            std::future::pending::<()>().await;
        }
        self.arrivals.offered(offers).await
    }
}

/// A post taken off the board as the program ends a round, and so never
/// written to it, goes into the round that follows.
#[tokio::test(flavor = "multi_thread")]
async fn a_post_picked_up_as_a_round_ends_is_sent_in_the_next() {
    let (team, mut session) = Team::with(Program::ClaudeCode).await;
    let (late, picked_up) = PickedUpLate::of(team.arrivals(&session.state));
    session.inputs = Some(late);
    // A reply of the wrong shape is what has the turn go on to another round.
    let shape = json!({
        "type": "object", "properties": { "answer": { "type": "string" } },
        "required": ["answer"], "additionalProperties": false,
    });
    session.schema = Some((shape, 1));
    let sender = team.clone();
    let ran = session
        .run(
            vec![user("Draft the page.")],
            "Draft the page.",
            [
                part(move |mut stage| async move {
                    claude_takes_messages(&mut stage).await;
                    sender.post("Use wide gutters.").await;
                    picked_up.notified().await;
                    claude_says(&mut stage, "first", "Narrow gutters.").await;
                    stage.say(claude_done()).await;
                    assert!(stage.hear().await.is_none());
                }),
                part(move |mut stage| async move {
                    let first = claude_takes_messages(&mut stage).await;
                    let post = claude_hears(&mut stage, "Use wide gutters.").await;
                    stage.say(claude_requesting(&[&first, &post])).await;
                    claude_says(&mut stage, "second", r#"{"answer":"wide"}"#).await;
                    stage.say(claude_done()).await;
                    assert!(stage.hear().await.is_none());
                }),
            ],
        )
        .await;
    assert_eq!(ran.reply(), r#"{"answer":"wide"}"#);
    let delivery = team.delivery(&ran).await;
    assert!(whole_in(&ran, &delivery, true), "{delivery:?}");
}

/// Reads the board, and takes a moment over it.
struct SlowRead;

#[async_trait::async_trait]
impl Tool for SlowRead {
    fn name(&self) -> &str {
        "workflow_inspect"
    }

    fn description(&self) -> &str {
        "Read the board."
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    async fn execute(
        &self,
        arguments: Value,
        _: &dyn swage_tool::context::ToolContext,
    ) -> Result<Value, swage_core::ToolError> {
        tokio::time::sleep(Duration::from_millis(300)).await;
        Ok(arguments)
    }
}

/// A worker's program ends just after its model was handed the board with a
/// waiting post in it. Nobody can tell whether the model saw it.
#[tokio::test(flavor = "multi_thread")]
async fn a_post_read_just_before_the_program_ended_may_have_arrived() {
    let (team, session) = Team::with(Program::ClaudeCode).await;
    let post = team.post("Use wide gutters.").await;
    let read = json!({
        "run_id": team.run, "post": {"post_id": post.id, "body": "Use wide gutters."}
    });
    let ran = session
        .run_with_dispatcher(
            vec![user("Draft the page.")],
            "Draft the page.",
            [part(move |mut stage| async move {
                let first = stage.hear().await.unwrap();
                let mut init = claude_opens("one");
                init["claude_code_version"] = json!("2.1.358");
                stage.say(init).await;
                stage.say(claude_requesting(&[&first["uuid"]])).await;
                claude_calls(&mut stage, "workflow_inspect").await;
                let patience = Duration::from_secs(5);
                let tool = "workflow_inspect";
                assert!(claude_call_over_the_link(&stage, tool, &read, patience).await);
                tokio::time::sleep(Duration::from_millis(600)).await;
            })],
            ToolDispatcher::allow_all([Arc::new(SlowRead) as Arc<dyn Tool>]),
        )
        .await;
    assert!(ran.result.is_err());
    let delivery = team.delivery(&ran).await;
    assert!(
        matches!(
            delivery,
            BoardDeliveryState::Waiting {
                may_have_arrived: true
            }
        ),
        "{delivery:?}"
    );
}

/// What the worker's model read for itself is not sent to it again. A read
/// it gave up on gave it nothing, and the post is then still to be sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_given_up_before_its_result_leaves_the_post_to_be_sent() {
    for given_up in [false, true] {
        let (team, session) = Team::with(Program::ClaudeCode).await;
        let post = team.post("Use wide gutters.").await;
        let read = json!({
            "run_id": team.run, "post": {"post_id": post.id, "body": "Use wide gutters."}
        });
        let ran = session
            .run_with_dispatcher(
                vec![user("Draft the page.")],
                "Draft the page.",
                [part(move |mut stage| async move {
                    let patience = Duration::from_millis(if given_up { 100 } else { 5_000 });
                    let tool = "workflow_inspect";
                    let first = stage.hear().await.unwrap();
                    let mut init = claude_opens("one");
                    init["claude_code_version"] = json!("2.1.358");
                    stage.say(init).await;
                    let answered = claude_call_over_the_link(&stage, tool, &read, patience).await;
                    assert_eq!(answered, !given_up);
                    // Long enough for the read to have ended had it gone on.
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    stage.say(claude_requesting(&[&first["uuid"]])).await;
                    if given_up {
                        let post = claude_hears(&mut stage, "Use wide gutters.").await;
                        stage.say(claude_requesting(&[&first["uuid"], &post])).await;
                    } else {
                        // Time for it to be sent, if it were going to be.
                        let sent = tokio::time::timeout(Duration::from_millis(500), stage.hear());
                        assert!(sent.await.is_err());
                    }
                    claude_says(&mut stage, "second", "Wide gutters it is.").await;
                    stage.say(claude_done()).await;
                    assert!(stage.hear().await.is_none());
                })],
                ToolDispatcher::allow_all([Arc::new(SlowRead) as Arc<dyn Tool>]),
            )
            .await;
        assert_eq!(ran.reply(), "Wide gutters it is.");
        let delivery = team.delivery(&ran).await;
        assert!(whole_in(&ran, &delivery, given_up), "{delivery:?}");
    }
}
