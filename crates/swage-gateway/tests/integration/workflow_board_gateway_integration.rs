#![allow(clippy::unwrap_used)]

use std::{
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use reqwest::Method;
use serde_json::{Value, json};
use swage_core::{CompletionRequest, FinishReason, StreamChunk};
use swage_gateway::{
    server::build_router,
    state::AppState,
    tool::{Tool, ToolDispatcher, workflow_run::WorkflowRunTool, workflows},
};
use swage_protocol::client::workflow::board::{
    BoardDeliveryReason, BoardDeliveryState, BoardReceipt, BoardWorkerTurn, WorkflowBoard,
};
use swage_storage::{SqliteStorage, TopicStore};
use uuid::Uuid;

use crate::support::{
    CapturingProvider, journey, live_http_json, register_agent, scratch_tempdir, start_live_server,
    text_round,
};

// Only the test's stage events give the writer a turn. No post or link
// reaches the writer through the prompts, even when a run is replayed.
const SCRIPT: &str = r#"
    const writer = await session({
        agent: "editor", label: "writer", tools: ["workflow_board_read", "workflow_board_post"]
    });
    await openBoard({workers: [
        {worker_id: writer.workerId, address: "writer", responsibility: "Prepare the copy"}
    ]});
    await awaitEvent({kinds: ["stage.draft"]});
    await openDiscussion({title: "Brief", body: args.brief, followers: ["writer", "operator"]});
    await send(writer, "Draft", {maxAttempts: 1});
    for (const stage of args.stages) {
        await awaitEvent({kinds: [stage]});
        await send(writer, stage, {maxAttempts: 1});
    }
    await close(writer);
    return "done";
"#;

struct Gateway {
    address: SocketAddr,
    server: tokio::task::JoinHandle<()>,
    requests: Arc<Mutex<Vec<CompletionRequest>>>,
}

impl Gateway {
    async fn start(
        root: &Path,
        storage: Arc<SqliteStorage>,
        rounds: Vec<Vec<StreamChunk>>,
    ) -> Self {
        Self::with_config(root, storage, rounds, Default::default()).await
    }

    async fn with_config(
        root: &Path,
        storage: Arc<SqliteStorage>,
        rounds: Vec<Vec<StreamChunk>>,
        config: swage_config::ResolvedConfig,
    ) -> Self {
        let (provider, requests) = CapturingProvider::new("board-writer", rounds);
        Self::serving(root, storage, Arc::new(provider), requests, config).await
    }

    async fn serving(
        root: &Path,
        storage: Arc<SqliteStorage>,
        provider: Arc<dyn swage_provider::LlmProvider>,
        requests: Arc<Mutex<Vec<CompletionRequest>>>,
        config: swage_config::ResolvedConfig,
    ) -> Self {
        Self::of(Self::state(root, storage, provider, config), requests).await
    }

    fn state(
        root: &Path,
        storage: Arc<SqliteStorage>,
        provider: Arc<dyn swage_provider::LlmProvider>,
        config: swage_config::ResolvedConfig,
    ) -> AppState {
        AppState::new_with_config_root(
            storage.clone(),
            storage,
            provider,
            config,
            ToolDispatcher::allow_all(vec![
                Arc::new(WorkflowRunTool) as Arc<dyn Tool>,
                Arc::new(workflows::INSPECT),
                Arc::new(workflows::CONTROL),
            ]),
            None,
            root.to_owned(),
        )
    }

    async fn of(state: AppState, requests: Arc<Mutex<Vec<CompletionRequest>>>) -> Self {
        let (address, server) = start_live_server(build_router(state)).await;
        Self {
            address,
            server,
            requests,
        }
    }

    async fn request(&self, path: &str, body: Option<Value>) -> Value {
        let method = if body.is_some() {
            Method::POST
        } else {
            Method::GET
        };
        let (status, result) = live_http_json(self.address, method, path, body).await;
        assert!(status.is_success(), "{path}: {status} {result}");
        result
    }

    async fn cannot_participate(&self, id: Uuid, discussion: Uuid) {
        let path = board_path(id);
        let follow = json!({"discussion_id": discussion, "following": true});
        for (url, body) in [
            (format!("{path}/following"), follow),
            (path, reply(discussion, "Rejected reply")),
        ] {
            let (status, result) =
                live_http_json(self.address, Method::POST, &url, Some(body)).await;
            assert!(status.is_client_error(), "{url}: {status} {result}");
        }
    }

    async fn run(&self, topic: Uuid, brief: &str, stages: &[&str]) -> Uuid {
        let body =
            json!({"source": SCRIPT, "args": {"brief": brief, "stages": stages}, "budget": null});
        let started = self
            .request(&format!("/api/topics/{topic}/workflow-runs"), Some(body))
            .await;
        let id = started["id"].as_str().unwrap().parse().unwrap();
        self.wait(id, "stage.draft").await;
        let board = self.board(id).await;
        assert!(
            !board.ended
                && board.posts.is_empty()
                && board.followers.is_empty()
                && board.deliveries.is_empty()
        );
        id
    }

    // Two consecutive waits can both look parked. Check which event is due.
    async fn wait(&self, id: Uuid, next: &str) {
        loop {
            let detail = self
                .request(&format!("/api/workflow-runs/{id}"), None)
                .await;
            match detail["run"]["state"].as_str() {
                Some("completed") => {
                    assert_eq!(next, "completed");
                    return;
                }
                Some("parked") => {
                    assert_eq!(detail["has_board"], true);
                    if detail["journal"].as_array().unwrap().iter().any(|entry| {
                        entry["status"] == "started" && entry["request"]["kinds"][0] == next
                    }) {
                        return;
                    }
                }
                Some("running") => (),
                _ => panic!("waiting for {next}: {detail}"),
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn stage(&self, id: Uuid, stage: &str, next: &str) -> WorkflowBoard {
        let event = json!({"kind": stage, "payload": null});
        self.request(&format!("/api/workflow-runs/{id}/events"), Some(event))
            .await;
        self.wait(id, next).await;
        self.board(id).await
    }

    async fn board(&self, id: Uuid) -> WorkflowBoard {
        let board: WorkflowBoard =
            serde_json::from_value(self.request(&board_path(id), None).await).unwrap();
        assert_eq!(board.directory.run_id, id);
        assert!(board.posts.iter().all(|post| post.run_id == id));
        assert!(
            board
                .deliveries
                .iter()
                .all(|delivery| delivery.run_id == id)
        );
        board
    }

    async fn post(&self, id: Uuid, body: Value) -> BoardReceipt {
        serde_json::from_value(self.request(&board_path(id), Some(body)).await).unwrap()
    }

    async fn follow(&self, id: Uuid, discussion: Uuid, following: bool) {
        let body = json!({"discussion_id": discussion, "following": following});
        let snapshot = self
            .request(&format!("{}/following", board_path(id)), Some(body))
            .await;
        let board: WorkflowBoard = serde_json::from_value(snapshot).unwrap();
        assert_eq!(follows(&board, "operator", discussion), following);
    }

    fn take_inputs(&self, expected: usize) -> Vec<String> {
        let requests = std::mem::take(&mut *self.requests.lock().unwrap());
        assert_eq!(
            requests.len(),
            expected,
            "unexpected number of provider calls"
        );
        for name in ["workflow_inspect", "workflow_control"] {
            assert!(
                requests[0]
                    .tool_definitions
                    .iter()
                    .any(|tool| tool["name"] == name),
                "the writer was not offered {name}"
            );
        }
        requests
            .iter()
            .map(|request| serde_json::to_string(&request.messages).unwrap())
            .collect()
    }
}

fn board_path(id: Uuid) -> String {
    format!("/api/workflow-runs/{id}/board")
}

fn reply(discussion: Uuid, body: &str) -> Value {
    json!({
        "request_id": Uuid::new_v4(), "body": body, "addressed": [],
        "destination": {"kind": "discussion", "discussion_id": discussion},
        "reply_to": discussion
    })
}

fn member(board: &WorkflowBoard, address: &str) -> Uuid {
    board
        .directory
        .members
        .iter()
        .find(|m| m.address == address)
        .unwrap()
        .id
}

fn cannot_post(board: &WorkflowBoard, address: &str) -> bool {
    let id = member(board, address);
    let members = &board.directory.members;
    members.iter().find(|m| m.id == id).unwrap().cannot_post
}

fn follows(board: &WorkflowBoard, address: &str, discussion: Uuid) -> bool {
    let id = member(board, address);
    board
        .followers
        .iter()
        .any(|f| f.member_id == id && f.discussion_id == discussion)
}

fn inbox(board: &WorkflowBoard) -> Vec<&str> {
    let person = member(board, "operator");
    let mut posts: Vec<_> = board
        .deliveries
        .iter()
        .filter(|d| d.member_id == person)
        .map(|d| {
            assert!(matches!(d.delivery, BoardDeliveryState::Inbox { .. }));
            board
                .posts
                .iter()
                .find(|post| post.id == d.post_id)
                .unwrap()
        })
        .collect();
    posts.sort_by_key(|post| post.seq);
    posts
        .into_iter()
        .map(|post| post.post.body.as_str())
        .collect()
}

fn call(id: &str, name: &str, arguments: Value) -> Vec<StreamChunk> {
    vec![
        StreamChunk::ToolUse {
            call_id: id.into(),
            name: name.into(),
            arguments,
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse),
        },
    ]
}

fn open(body: &str) -> Vec<StreamChunk> {
    call(
        "open",
        "workflow_control",
        json!({
            "action": "discussion_open", "title": "Layout", "body": body, "send_id": "layout"
        }),
    )
}

fn respond(id: &str, discussion: Uuid, body: &str) -> Vec<StreamChunk> {
    call(
        id,
        "workflow_control",
        json!({
            "action": "discussion_reply", "discussion_id": discussion,
            "reply_to": discussion, "body": body, "send_id": id
        }),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn only_followers_in_the_right_run_receive_public_posts() {
    journey(two_runs()).await;
}

async fn two_runs() {
    let root = scratch_tempdir();
    let db = root.path().join("swage.db");
    let storage = Arc::new(SqliteStorage::open(&db).unwrap());
    let topic = storage.general_scope().await.unwrap().id;
    register_agent(storage.as_ref(), "editor").await;
    let gateway = Gateway::start(
        root.path(),
        storage,
        vec![
            open("Two columns"),
            text_round("Ready"),
            open("One column"),
            text_round("Ready"),
        ],
    )
    .await;
    let spring = gateway
        .run(
            topic,
            "Spring catalogue",
            &["stage.review", "stage.revise", "stage.finish"],
        )
        .await;
    let winter = gateway
        .run(topic, "Winter catalogue", &["stage.review"])
        .await;
    let first = gateway.stage(spring, "stage.draft", "stage.review").await;
    let second = gateway.stage(winter, "stage.draft", "stage.review").await;
    let drafts = gateway.take_inputs(4);
    for tool in ["workflow_inspect", "workflow_control"] {
        assert!(drafts[0].contains(tool));
    }
    assert!(drafts[0].contains("Spring catalogue") && !drafts[0].contains("Winter catalogue"));
    assert!(drafts[2].contains("Winter catalogue") && !drafts[2].contains("Spring catalogue"));
    assert_ne!(member(&first, "writer"), member(&second, "writer"));
    assert_eq!(inbox(&first), ["Spring catalogue"]);
    assert_eq!(inbox(&second), ["Winter catalogue"]);
    let brief = first.posts[0].id;
    let layout = first.posts[1].id;
    let other = second.posts[1].id;
    for board in [&first, &second] {
        assert_eq!(board.posts[1].author_id, member(board, "writer"));
        assert_eq!(board.posts[1].source.agent_id.as_deref(), Some("editor"));
    }
    assert_ne!(layout, other);
    assert_eq!(first.posts[1].post.body, "Two columns");
    assert_eq!(second.posts[1].post.body, "One column");
    assert!(follows(&first, "writer", layout));

    // The same role and agent in the same topic cannot receive the other job's posts.
    gateway.cannot_participate(winter, layout).await;
    // A link must name a post in this discussion. Neither an unsupported
    // target nor a bad link can deliver a partial send to followers.
    for change in [
        json!({"reply_to": other}),
        json!({"reply_to": brief}),
        json!({"answers": layout}),
        json!({"destination": {"kind": "direct"}}),
        json!({"addressed":[{"kind":"mention", "member_id":member(&first,"script")}]}),
        json!({"addressed":[{"kind":"question", "member_id":member(&first,"operator")}]}),
        json!({"addressed":[{"kind":"specialist", "member_id":member(&first,"writer"), "task":"Check"}]}),
    ] {
        let mut rejected = reply(layout, "Not for delivery");
        rejected
            .as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        let (status, _) = live_http_json(
            gateway.address,
            Method::POST,
            &board_path(spring),
            Some(rejected),
        )
        .await;
        assert!(status.is_client_error());
    }
    let untouched = gateway.board(spring).await;
    assert_eq!(untouched.posts.len(), first.posts.len());
    assert_eq!(untouched.deliveries.len(), first.deliveries.len());
    let correction = reply(layout, "Use three columns");
    let sent = gateway.post(spring, correction.clone()).await;
    assert_eq!(sent.post.author_id, member(&first, "operator"));
    assert_eq!(sent.post.post.reply_to, Some(layout));
    assert!(!sent.following && !sent.already_sent);
    assert_eq!(sent.goes_to, ["writer"]);
    let retry = gateway.post(spring, correction.clone()).await;
    assert!(retry.already_sent);
    assert_eq!(retry.post.id, sent.post.id);
    gateway
        .post(winter, reply(other, "Keep a wide margin"))
        .await;
    // Leave no room for a short reply. Its words already feature in
    // the request, so only its own notice can show what arrived.
    let long = gateway
        .post(winter, reply(other, &"long detail ".repeat(1800)))
        .await;
    let short = gateway.post(winter, reply(other, "margin")).await;
    let opening = json!({
        "request_id": Uuid::new_v4(), "destination": {"kind": "open", "title": "Colour proofs"},
        "body": "Use indigo ink", "addressed": []
    });
    let opened = gateway.post(spring, opening).await;
    assert!(opened.following && opened.goes_to.is_empty());
    let colour = opened.post.id;
    gateway.follow(spring, brief, false).await;
    assert!(gateway.requests.lock().unwrap().is_empty());
    gateway.server.abort();
    let _ = gateway.server.await;

    // Reopen the store while both writers have posts waiting for their next scheduled turn.
    let gateway = Gateway::start(
        root.path(),
        Arc::new(SqliteStorage::open(&db).unwrap()),
        vec![
            call(
                "open_notice",
                "workflow_inspect",
                json!({"view":"discussions","post_id":short.post.id}),
            ),
            text_round("Winter ready"),
            call(
                "browse",
                "workflow_inspect",
                json!({"view": "discussions", "after_post_seq": sent.post.seq}),
            ),
            call(
                "read",
                "workflow_inspect",
                json!({"view":"discussions","post_id":colour}),
            ),
            respond("ink", colour, "Indigo is available"),
            respond("columns", layout, "Three columns fit"),
            call(
                "leave",
                "workflow_control",
                json!({"action":"discussion_leave","discussion_id":brief}),
            ),
            text_round("Reviewed"),
            call(
                "follow",
                "workflow_control",
                json!({"action":"discussion_follow","discussion_id":colour}),
            ),
            respond("revised", layout, "Gutters adjusted"),
            text_round("Revised"),
            respond("final", layout, "Margins checked"),
            text_round("Finished"),
        ],
    )
    .await;
    let winter_board = gateway.stage(winter, "stage.review", "completed").await;
    let winter_inputs = gateway.take_inputs(2);
    assert!(winter_inputs[0].contains("Keep a wide margin"));
    assert!(!winter_inputs[0].contains("Use three columns"));
    assert!(!winter_inputs[0].contains(&layout.to_string()));
    assert_eq!(winter_board.posts.len(), 5);
    assert!(winter_inputs[1].contains(&short.post.id.to_string()));
    for (receipt, notice) in [(long, true), (short, false)] {
        assert!(winter_inputs[0].contains(&receipt.post.id.to_string()));
        assert!(
            winter_board
                .deliveries
                .iter()
                .any(|delivery| delivery.post_id == receipt.post.id
                    && matches!(
                        delivery.delivery,
                        BoardDeliveryState::Sent {
                            notice_only,
                            ..
                        } if notice_only == notice
                    ))
        );
    }
    assert_eq!(inbox(&winter_board), ["Winter catalogue"]);

    let reviewed = gateway.stage(spring, "stage.review", "stage.revise").await;
    let review = gateway.take_inputs(6);
    let received = reviewed
        .deliveries
        .iter()
        .find(|d| d.post_id == sent.post.id && d.member_id == member(&reviewed, "writer"))
        .unwrap();
    let BoardDeliveryState::Sent {
        turn_id,
        notice_only: false,
        ..
    } = received.delivery
    else {
        panic!("the review should have carried the correction in full: {received:?}");
    };
    assert_eq!(
        reviewed
            .posts
            .iter()
            .find(|p| p.post.body == "Three columns fit")
            .unwrap()
            .source
            .turn_id,
        Some(turn_id)
    );
    assert_eq!(review[0].matches("Use three columns").count(), 1);
    assert!(review[0].contains(&sent.post.id.to_string()));
    assert!(!review[0].contains("Colour proofs") && !review[0].contains("Use indigo ink"));
    assert!(review[1].contains("Colour proofs") && review[1].contains(&colour.to_string()));
    assert!(review[2].contains("Use indigo ink"));
    for input in &review {
        assert!(!input.contains("Keep a wide margin") && !input.contains(&other.to_string()));
    }
    let answer = reviewed
        .posts
        .iter()
        .find(|p| p.post.body == "Three columns fit")
        .unwrap();
    assert_eq!(answer.post.reply_to, Some(layout));
    assert_eq!(answer.author_id, member(&reviewed, "writer"));
    assert!(!follows(&reviewed, "operator", brief));
    assert!(!follows(&reviewed, "writer", brief));
    assert!(!follows(&reviewed, "operator", layout));
    assert!(!follows(&reviewed, "writer", colour));
    assert_eq!(
        inbox(&reviewed),
        ["Spring catalogue", "Indigo is available"]
    );

    gateway.follow(spring, layout, true).await;
    gateway.post(spring, reply(brief, "Brief amended")).await;
    gateway
        .post(spring, reply(colour, "Try violet instead"))
        .await;
    let revised = gateway.stage(spring, "stage.revise", "stage.finish").await;
    // The first task survived reopening the store. The correction belongs
    // to the review task alone, even after leaving the discussion.
    {
        let requests = gateway.requests.lock().unwrap();
        let inputs: Vec<_> = requests[0]
            .messages
            .iter()
            .filter(|m| m.is_from_person())
            .map(|m| m.text_content())
            .collect();
        let draft = inputs.iter().find(|input| input.contains("Draft")).unwrap();
        assert!(draft.contains("Spring catalogue"));
        let review = inputs
            .iter()
            .find(|input| input.contains("stage.review"))
            .unwrap();
        assert_eq!(review.matches("Use three columns").count(), 1);
        assert!(review.contains(&layout.to_string()));
        let current = inputs.last().unwrap();
        assert!(current.contains("stage.revise"));
        assert!(!current.contains("Use three columns"));
    }
    let revision = gateway.take_inputs(3);
    assert!(!revision[0].contains("Brief amended") && !revision[0].contains("Try violet instead"));
    assert!(follows(&revised, "writer", colour));
    let expected = [
        "Spring catalogue",
        "Indigo is available",
        "Gutters adjusted",
    ];
    assert_eq!(inbox(&revised), expected);

    gateway.follow(spring, layout, false).await;
    gateway.post(spring, reply(colour, "Violet approved")).await;
    let ended = gateway.stage(spring, "stage.finish", "completed").await;
    let final_inputs = gateway.take_inputs(2);
    assert!(final_inputs[0].contains("Violet approved"));
    assert!(!final_inputs[0].contains("Try violet instead"));
    assert!(ended.ended);
    assert_eq!(ended.posts.last().unwrap().post.body, "Margins checked");
    assert_eq!(inbox(&ended), expected);
    gateway.cannot_participate(spring, layout).await;
    let confirmed = gateway.post(spring, correction).await;
    assert!(confirmed.already_sent);
    assert_eq!(confirmed.post.id, sent.post.id);
    assert_eq!(confirmed.goes_to, sent.goes_to);
    let archived = gateway.board(spring).await;
    assert_eq!(archived.posts.len(), ended.posts.len());
    assert!(!follows(&archived, "operator", layout));
    gateway.server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_definition_and_grants_alone_give_no_worker_a_board() {
    journey(async {
        let root = scratch_tempdir();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap().id;
        register_agent(storage.as_ref(), "editor").await;
        let gateway = Gateway::start(root.path(), storage, vec![text_round("Done")]).await;
        let source = r#"
            const worker = await session({
                agent: "editor", tools: ["workflow_board_read", "workflow_board_post"]
            });
            await send(worker, "Prepare the print edition");
            await close(worker);
        "#;
        let started = gateway
            .request(
                &format!("/api/topics/{topic}/workflow-runs"),
                Some(json!({"source":source, "args":{}, "budget":null})),
            )
            .await;
        let id = serde_json::from_value(started["id"].clone()).unwrap();
        gateway.wait(id, "completed").await;
        let (status, _) = live_http_json(gateway.address, Method::GET, &board_path(id), None).await;
        assert_eq!(status, 404);
        let requests = gateway.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            !requests[0]
                .tool_definitions
                .iter()
                .any(|t| t["name"] == "workflow_inspect" || t["name"] == "workflow_control")
        );
        gateway.server.abort();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_without_tool_support_gets_the_post_without_offers_it_cannot_use() {
    journey(async {
        let root = scratch_tempdir();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap().id;
        register_agent(storage.as_ref(), "editor").await;
        let mut config = swage_config::ResolvedConfig::default();
        config.providers.entries.insert(
            "local".into(),
            swage_config::ProviderEndpointConfig {
                protocol: swage_config::Protocol::OpenAi,
                base_url: Some("http://mock-provider.invalid/v1".into()),
                ..Default::default()
            },
        );
        config.models.default = "writer".into();
        config.models.entries.insert(
            "writer".into(),
            swage_config::ModelEndpointConfig {
                provider_id: "local".into(),
                model_id: "board-writer".into(),
                capabilities: swage_config::ModelCapabilitiesConfig {
                    supports_tools: Some(false),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let gateway =
            Gateway::with_config(root.path(), storage, vec![text_round("Done")], config).await;
        let brief = format!("Print in blue. {}", "detail ".repeat(3000));
        let run = gateway.run(topic, &brief, &[]).await;
        assert!(cannot_post(&gateway.board(run).await, "writer"));
        let board = gateway.stage(run, "stage.draft", "completed").await;
        gateway.server.abort();
        let requests = gateway.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].tool_definitions.is_empty());
        let input = serde_json::to_string(&requests[0].messages).unwrap();
        assert!(input.contains("Print in blue."));
        assert!(input.contains(&board.posts[0].id.to_string()));
        assert!(!input.contains(&brief));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn when_idle_question_wakes_worker_once_and_unanswered_request_survives_restart() {
    use swage_protocol::client::workflow::board::{AddressedTurns, BoardDestination};

    journey(async {
        let root = scratch_tempdir();
        let db = root.path().join("board-questions.db");
        let storage = Arc::new(SqliteStorage::open(&db).unwrap());
        let topic = storage.general_scope().await.unwrap().id;
        register_agent(storage.as_ref(), "editor").await;
        let gateway = Gateway::start(
            root.path(),
            storage,
            vec![text_round("Seen question"), text_round("Done")],
        )
        .await;
        let source = r#"
            const dev = await session({
                agent: "editor", label: "workflow", tools: ["workflow_board_read", "workflow_board_post"]
            });
            await openBoard({
                addressed_turns: "when_idle",
                workers: [
                    {worker_id: dev.workerId, address: "workflow", responsibility: "Implementation"}
                ]
            });
            await openDiscussion({title: "Schema", body: "Opening notes."});
            const due = await awaitEvent({kinds: ["board.worker_due"]});
            if (due.payload.worker_id !== dev.workerId) {
                throw new Error("wrong worker woke");
            }
            await send(dev, "Handle addressed board mail", {maxAttempts: 1});
            await awaitEvent({kinds: ["stage.finish"]});
            await close(dev);
            return "finished";
        "#;
        let started = gateway
            .request(
                &format!("/api/topics/{topic}/workflow-runs"),
                Some(json!({"source": source, "args": {}, "budget": null})),
            )
            .await;
        let run_id: Uuid = started["id"].as_str().unwrap().parse().unwrap();
        gateway.wait(run_id, "board.worker_due").await;
        let initial = gateway.board(run_id).await;
        assert_eq!(initial.directory.addressed_turns, AddressedTurns::WhenIdle);
        let dev_id = member(&initial, "workflow");
        let discussion_id = initial.posts[0].id;
        // Dev did not follow the opening discussion.
        assert!(!follows(&initial, "workflow", discussion_id));

        // External callers cannot forge board.worker_due.
        let (spoof_status, _) = live_http_json(
            gateway.address,
            Method::POST,
            &format!("/api/workflow-runs/{run_id}/events"),
            Some(json!({"kind": "board.worker_due", "payload": {"worker_id": dev_id}})),
        )
        .await;
        assert!(spoof_status.is_client_error());

        // Asking a public question of non-follower dev wakes the parked run automatically.
        let question = gateway
            .post(
                run_id,
                json!({
                    "request_id": Uuid::new_v4(),
                    "destination": {"kind": "discussion", "discussion_id": discussion_id},
                    "body": "What happens when the last field is missing?",
                    "addressed": [{"kind": "question", "member_id": dev_id}],
                    "reply_to": discussion_id,
                    "answers": null
                }),
            )
            .await;
        assert_eq!(question.goes_to, vec!["workflow"]);
        assert_eq!(question.addressed_turns, AddressedTurns::WhenIdle);
        assert_eq!(question.deliveries.len(), 1);
        assert_eq!(question.deliveries[0].reason, BoardDeliveryReason::Question);

        // Wait until the script finishes dev's woken turn and parks on stage.finish.
        gateway.wait(run_id, "stage.finish").await;
        {
            let requests = gateway.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            let sent_text = requests[0]
                .messages
                .iter()
                .rev()
                .find(|m| m.is_from_person())
                .unwrap()
                .text_content();
            assert!(sent_text.contains("What happens when the last field is missing?"));
        }

        // Send a direct message linking the public post while the run is parked.
        let dm = gateway
            .post(
                run_id,
                json!({
                    "request_id": Uuid::new_v4(),
                    "destination": {"kind": "direct"},
                    "body": "Private follow-up on that question.",
                    "addressed": [{"kind": "question", "member_id": dev_id}],
                    "reply_to": question.post.id,
                    "answers": null
                }),
            )
            .await;
        assert!(matches!(dm.post.post.destination, BoardDestination::Direct));
        assert_eq!(dm.post.post.reply_to, Some(question.post.id));

        // Simulate gateway restart by stopping server and reopening SQLite from disk.
        gateway.server.abort();
        let reopened = Arc::new(SqliteStorage::open(&db).unwrap());
        let gateway2 =
            Gateway::start(root.path(), reopened, vec![text_round("After restart")]).await;
        let after_restart = gateway2.board(run_id).await;
        // Dev is still NOT a follower.
        assert!(!follows(&after_restart, "workflow", discussion_id));
        // First question was delivered in a turn but remains unanswered!
        let first_delivery = after_restart
            .deliveries
            .iter()
            .find(|d| d.post_id == question.post.id && d.member_id == dev_id)
            .unwrap();
        assert!(matches!(
            first_delivery.delivery,
            BoardDeliveryState::Sent {
                notice_only: false,
                turn_state: swage_protocol::client::conversation::TurnState::Completed,
                ..
            }
        ));
        assert_eq!(first_delivery.answer_post_id, None);
        // Second direct question is still waiting and unanswered!
        let dm_delivery = after_restart
            .deliveries
            .iter()
            .find(|d| d.post_id == dm.post.id && d.member_id == dev_id)
            .unwrap();
        assert!(matches!(dm_delivery.delivery, BoardDeliveryState::Waiting { .. }));
        assert_eq!(dm_delivery.answer_post_id, None);

        // Finish the run; unanswered waiting DM becomes Missed ("run ended") and closed worker is unavailable.
        let ended = gateway2.stage(run_id, "stage.finish", "completed").await;
        assert!(ended.ended);
        let dev_after = ended
            .directory
            .members
            .iter()
            .find(|m| m.id == dev_id)
            .unwrap();
        assert!(!dev_after.available);
        let dm_after = ended
            .deliveries
            .iter()
            .find(|d| d.post_id == dm.post.id && d.member_id == dev_id)
            .unwrap();
        assert!(matches!(dm_after.delivery, BoardDeliveryState::Missed { .. }));
        gateway2.server.abort();
    })
    .await;
}

/// Gives each worker a turn when mail sent to it by name leaves it due one.
/// The first wait lets the test learn a question's id before anyone answers.
const ANSWERING_SCRIPT: &str = r#"
    const tools = ["workflow_board_read", "workflow_board_post"];
    const writer = await session({agent: "editor", label: "writer", tools});
    const checker = await session({agent: "editor", label: "checker", tools});
    const workers = {[writer.workerId]: writer, [checker.workerId]: checker};
    await openBoard({
        addressed_turns: "when_idle",
        workers: [
            {worker_id: writer.workerId, address: "writer", responsibility: "Prepare the copy"},
            {worker_id: checker.workerId, address: "checker", responsibility: "Check the proofs"}
        ]
    });
    await send(writer, "Draft the page", {maxAttempts: 1});
    await awaitEvent({kinds: ["stage.answers"]});
    for (;;) {
        const event = await awaitEvent({kinds: ["board.worker_due", "stage.finish"]});
        if (event.kind === "stage.finish") break;
        await send(workers[event.payload.worker_id], "Deal with your messages", {maxAttempts: 1});
    }
    await close(writer);
    await close(checker);
    return "done";
"#;

/// Two workers, and the person and a worker, ask and answer in private. Each
/// question reaches its reader once, across a restart, and each asker can
/// find the answer to the question they put.
#[tokio::test(flavor = "multi_thread")]
async fn private_questions_are_answered_both_ways_and_each_arrives_once() {
    journey(async {
        const FROM_WRITER: &str = "May the caption run over two lines?";
        const FROM_CHECKER: &str = "Two lines fit.";
        const FROM_PERSON: &str = "Which ink have you chosen?";
        const FROM_WRITER_TO_PERSON: &str = "Indigo, as on the cover.";

        let root = scratch_tempdir();
        let db = root.path().join("board-private.db");
        let storage = Arc::new(SqliteStorage::open(&db).unwrap());
        let topic = storage.general_scope().await.unwrap().id;
        register_agent(storage.as_ref(), "editor").await;
        let gateway = Gateway::start(
            root.path(),
            storage.clone(),
            vec![
                call(
                    "ask",
                    "workflow_control",
                    json!({
                        "action":"message_member", "to":"checker", "needs_answer":true,
                        "body":FROM_WRITER, "send_id":"caption"
                    }),
                ),
                text_round("Drafted"),
            ],
        )
        .await;
        let started = gateway
            .request(
                &format!("/api/topics/{topic}/workflow-runs"),
                Some(json!({"source":ANSWERING_SCRIPT, "args":{}, "budget":null})),
            )
            .await;
        let run: Uuid = started["id"].as_str().unwrap().parse().unwrap();
        gateway.wait(run, "stage.answers").await;
        gateway.take_inputs(2);
        // The person's own view leaves out what the workers say in private.
        let theirs = gateway.board(run).await;
        assert!(theirs.posts.is_empty());
        let asked = gateway
            .post(
                run,
                json!({
                    "request_id": Uuid::new_v4(), "destination": {"kind": "direct"},
                    "body": FROM_PERSON,
                    "addressed": [{"kind": "question", "member_id": member(&theirs, "writer")}]
                }),
            )
            .await
            .post
            .id;
        // The question wakes the run, which goes back to waiting for its cue.
        gateway.wait(run, "stage.answers").await;
        let all = swage_storage::WorkflowStore::board_snapshot(storage.as_ref(), run)
            .await
            .unwrap();
        let between = all
            .posts
            .iter()
            .find(|post| post.post.body == FROM_WRITER)
            .unwrap()
            .id;
        gateway.server.abort();
        let _ = gateway.server.await;
        drop(storage);

        let answer = |id: &str, question: Uuid, body: &str| {
            call(
                id,
                "workflow_control",
                json!({
                    "action":"answer_member", "reply_to":question, "body":body, "send_id":id
                }),
            )
        };
        let storage = Arc::new(SqliteStorage::open(&db).unwrap());
        let gateway = Gateway::start(
            root.path(),
            storage.clone(),
            vec![
                answer("two-lines", between, FROM_CHECKER),
                text_round("Checked"),
                answer("ink", asked, FROM_WRITER_TO_PERSON),
                text_round("Answered"),
                text_round("Done"),
            ],
        )
        .await;
        let theirs = gateway
            .stage(run, "stage.answers", "board.worker_due")
            .await;
        // One turn each. The answer that came while the writer was already
        // due a turn went out with the person's question.
        let inputs = gateway.take_inputs(4);
        assert_eq!(inputs[0].matches(FROM_WRITER).count(), 1);
        assert!(inputs[0].contains(&between.to_string()));
        assert!(!inputs[0].contains(FROM_PERSON));
        assert_eq!(inputs[2].matches(FROM_PERSON).count(), 1);
        assert_eq!(inputs[2].matches(FROM_CHECKER).count(), 1);

        assert_eq!(theirs.posts.len(), 2);
        assert_eq!(inbox(&theirs), [FROM_WRITER_TO_PERSON]);
        let settled = theirs
            .deliveries
            .iter()
            .find(|d| d.post_id == asked)
            .unwrap();
        assert_eq!(settled.answer_post_id, Some(theirs.posts[1].id));
        let all = swage_storage::WorkflowStore::board_snapshot(storage.as_ref(), run)
            .await
            .unwrap();
        assert_eq!(all.posts.len(), 4);
        for delivery in &all.deliveries {
            assert!(
                !matches!(delivery.delivery, BoardDeliveryState::Waiting { .. }),
                "{delivery:?}"
            );
        }
        let checked = all
            .deliveries
            .iter()
            .find(|d| d.post_id == between)
            .unwrap();
        assert!(checked.answer_post_id.is_some());

        // A later task still carries the original opening, with the
        // question linked to its answer instead of left outstanding.
        gateway
            .post(
                run,
                json!({
                    "request_id": Uuid::new_v4(), "destination": {"kind":"direct"},
                    "body":"Thank you. Carry on.",
                    "addressed":[{"kind":"mention","member_id":member(&theirs, "writer")}]
                }),
            )
            .await;
        while gateway.requests.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        gateway.wait(run, "board.worker_due").await;
        let requests = gateway.requests.lock().unwrap().clone();
        let previous = requests
            .last()
            .unwrap()
            .messages
            .iter()
            .find(|input| input.text_content().contains(FROM_PERSON))
            .unwrap();
        assert!(
            previous
                .text_content()
                .contains(&theirs.posts[1].id.to_string())
        );
        gateway.stage(run, "stage.finish", "completed").await;
        gateway.server.abort();
    })
    .await;
}

fn board_result(request: &CompletionRequest) -> Value {
    let message = request.messages.last().unwrap();
    let text = message
        .tool_replay()
        .into_iter()
        .flatten()
        .find_map(|part| match part {
            swage_core::ToolReplayPart::ToolResult { content, .. } => Some(content.clone()),
            _ => None,
        })
        .unwrap_or_else(|| message.text_content());
    swage_core::board_post::structured(&text).unwrap_or_else(|| panic!("{text}"))
}

/// A script is given what its workers replied, a private message they repeat
/// included, and the run's page marks each reply that may hold one. The
/// script here fails, so that its page also lists the replies it recovered.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_private_message_reaches_the_script_and_is_marked_on_the_page() {
    journey(async {
        const ASIDE: &str = "The cover price is still a secret.";
        const SCRIPT: &str = r#"
            const tools = ["workflow_board_read", "workflow_board_post"];
            const writer = await session({agent: "editor", label: "writer", tools});
            const checker = await session({agent: "editor", label: "checker", tools});
            await openBoard({workers: [
                {worker_id: writer.workerId, address: "writer", responsibility: "Prepare the copy"},
                {worker_id: checker.workerId, address: "checker", responsibility: "Check the proofs"}
            ]});
            const before = await send(checker, "Look over the page", {maxAttempts: 1});
            await send(writer, "Draft the page", {maxAttempts: 1});
            const after = await send(checker, "Check the page", {maxAttempts: 1});
            throw new Error(JSON.stringify({before, after}));
        "#;
        let root = scratch_tempdir();
        let storage = Arc::new(SqliteStorage::open(&root.path().join("board.db")).unwrap());
        let topic = storage.general_scope().await.unwrap().id;
        register_agent(storage.as_ref(), "editor").await;
        let repeated = format!("The writer told me this: {ASIDE}");
        let gateway = Gateway::start(
            root.path(),
            storage,
            vec![
                text_round("Nothing to check yet"),
                call(
                    "tell",
                    "workflow_control",
                    json!({
                        "action":"message_member", "to":"checker", "body":ASIDE, "send_id":"price"
                    }),
                ),
                text_round("Drafted"),
                text_round(&repeated),
            ],
        )
        .await;
        let started = gateway
            .request(
                &format!("/api/topics/{topic}/workflow-runs"),
                Some(json!({"source":SCRIPT, "args":{}, "budget":null})),
            )
            .await;
        let path = format!("/api/workflow-runs/{}", started["id"].as_str().unwrap());
        let page = loop {
            let page = gateway.request(&path, None).await;
            if page["run"]["terminal_account"].is_object() {
                break page;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let error = page["run"]["error_message"].as_str().unwrap();
        assert!(error.contains("Nothing to check yet"), "{error}");
        assert!(error.contains(&repeated), "{error}");

        let marks = |replies: Vec<&Value>, said: fn(&Value) -> &Value| -> Vec<(String, Value)> {
            let mark = |reply: &&Value| {
                (
                    said(reply).as_str().unwrap().to_owned(),
                    reply["private_exchange"].clone(),
                )
            };
            replies.iter().map(mark).collect()
        };
        let journal = page["journal"].as_array().unwrap();
        let calls = journal
            .iter()
            .filter(|entry| entry["kind"] == "agent_call")
            .collect();
        let recovered = page["run"]["terminal_account"]["partial_results"]["results"]
            .as_array()
            .unwrap();
        let expected = [
            ("Nothing to check yet".to_owned(), Value::Null),
            ("Drafted".to_owned(), json!("reply_may_repeat")),
            (repeated, json!("reply_may_repeat")),
        ];
        assert_eq!(marks(calls, |entry| &entry["result"]["output"]), expected);
        assert_eq!(
            marks(recovered.iter().collect(), |result| &result["output"]),
            expected
        );
        gateway.server.abort();
    })
    .await;
}

/// An agent that starts a run and waits for it is handed the replies of a run
/// that failed. One that may repeat a private message comes back withheld.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_its_starter_waited_for_returns_recovered_replies_without_private_ones() {
    journey(async {
        const ASIDE: &str = "The cover price is still a secret.";
        const SCRIPT: &str = r#"
            const tools = ["workflow_board_post"];
            const writer = await session({agent: "editor", label: "writer", tools});
            const checker = await session({agent: "editor", label: "checker", tools});
            await openBoard({workers: [
                {worker_id: writer.workerId, address: "writer", responsibility: "Prepare the copy"},
                {worker_id: checker.workerId, address: "checker", responsibility: "Check the proofs"}
            ]});
            await send(writer, "Plan the page", {maxAttempts: 1});
            await send(writer, "Draft the page", {maxAttempts: 1});
            throw new Error("The press broke");
        "#;
        let root = scratch_tempdir();
        let storage = Arc::new(SqliteStorage::open(&root.path().join("board.db")).unwrap());
        let topic = storage.general_scope().await.unwrap().id;
        register_agent(storage.as_ref(), "editor").await;
        let gateway = Gateway::start(
            root.path(),
            storage,
            vec![
                call(
                    "start",
                    "workflow_run",
                    json!({"source":SCRIPT, "wait":true}),
                ),
                text_round("Two columns"),
                call(
                    "tell",
                    "workflow_control",
                    json!({
                        "action":"message_member", "to":"checker", "body":ASIDE, "send_id":"price"
                    }),
                ),
                text_round(&format!("I told the checker: {ASIDE}")),
                text_round("The press broke"),
            ],
        )
        .await;
        let sent = gateway
            .request(
                "/api/messages",
                Some(json!({
                    "sender_agent_id":"lead", "recipient_agent_id":"editor", "kind":"delegate",
                    "correlation_id":null, "topic_id":topic, "sender_turn_id":null,
                    "payload":{"task":"Get the page out"}
                })),
            )
            .await;
        let path = format!("/api/messages/{}", sent["id"].as_str().unwrap());
        while gateway.request(&path, None).await["status"] != "delivered" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let requests = gateway.requests.lock().unwrap();
        let told = serde_json::to_string(&requests.last().unwrap().messages).unwrap();
        assert!(told.contains("The press broke"), "{told}");
        assert!(told.contains("Two columns"), "{told}");
        assert!(told.contains("reply_withheld"), "{told}");
        // The script it wrote names no secret, so any sight of one is a reply.
        assert!(!told.contains(ASIDE), "{told}");
        drop(requests);
        gateway.server.abort();
    })
    .await;
}

/// A question to a worker that could not answer is still sent, and whoever
/// asks learns that it could not, whether or not it has had a turn yet.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_asks_a_worker_that_cannot_post_is_told_so() {
    journey(async {
        let root = scratch_tempdir();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap().id;
        register_agent(storage.as_ref(), "editor").await;
        let ask = |id: &str, to: &str| {
            call(
                id,
                "workflow_control",
                json!({
                    "action":"message_member", "to":to, "needs_answer":true,
                    "body":"Do two lines fit?", "send_id":id
                }),
            )
        };
        let gateway = Gateway::start(
            root.path(),
            storage,
            vec![
                ask("reader", "checker"),
                ask("colleague", "printer"),
                text_round("Asked"),
                text_round("Read"),
                text_round("Printed"),
                call("check", "workflow_inspect", json!({"view":"messages"})),
                ask("colleague", "printer"),
                text_round("Checked"),
            ],
        )
        .await;
        let source = r#"
            const read = "workflow_board_read", post = "workflow_board_post";
            const writer = await session({agent: "editor", tools: [read, post]});
            const checker = await session({agent: "editor", tools: [read]});
            const printer = await session({agent: "editor", tools: [read, post]});
            await openBoard({workers: [
                {worker_id: writer.workerId, address: "writer", responsibility: "Prepare the copy"},
                {worker_id: checker.workerId, address: "checker", responsibility: "Check the proofs"},
                {worker_id: printer.workerId, address: "printer", responsibility: "Print it"}
            ]});
            await send(writer, "Ask your colleagues", {maxAttempts: 1});
            await awaitEvent({kinds: ["stage.read"]});
            await send(checker, "Read your messages", {maxAttempts: 1});
            await send(printer, "Print the page", {maxAttempts: 1});
            await awaitEvent({kinds: ["stage.close"]});
            await close(printer);
            await send(writer, "Check your questions", {maxAttempts: 1});
            await awaitEvent({kinds: ["stage.finish"]});
        "#;
        let started = gateway
            .request(
                &format!("/api/topics/{topic}/workflow-runs"),
                Some(json!({"source": source, "args": {}, "budget": null})),
            )
            .await;
        let run: Uuid = started["id"].as_str().unwrap().parse().unwrap();
        gateway.wait(run, "stage.read").await;
        let told = |board: &WorkflowBoard| {
            ["writer", "checker", "printer"].map(|address| cannot_post(board, address))
        };
        assert_eq!(told(&gateway.board(run).await), [false, true, false]);
        {
            let requests = gateway.requests.lock().unwrap();
            let asked = &board_result(&requests[1])["recipients"][0];
            assert_eq!(asked["cannot_answer"], "no_way_to_post");
            assert!(board_result(&requests[2])["recipients"][0].get("cannot_answer").is_none());
        }
        let read = gateway.stage(run, "stage.read", "stage.close").await;
        assert_eq!(told(&read), [false, true, false]);
        let closed = gateway.stage(run, "stage.close", "stage.finish").await;
        assert!(!closed.ended);
        assert!(closed.directory.members.iter().any(|m| m.address == "printer" && !m.available));
        let requests = gateway.requests.lock().unwrap();
        let input = serde_json::to_string(&requests[3].messages).unwrap();
        assert!(input.contains("Do two lines fit?"), "{input}");
        assert!(can_answer(&requests[0]));
        assert!(!can_answer(&requests[3]));
        // A printer that could have answered has now left. A read and
        // a retry of the original send should give the same warning.
        let messages = board_result(&requests[6]);
        let retry = board_result(&requests[7]);
        assert_eq!(retry["already_sent"], true);
        for receipt in [&messages["asked"][1], &messages["posts"][1], &retry] {
            let printer = &receipt["recipients"][0];
            assert_eq!(printer["address"], "printer", "{receipt}");
            assert_eq!(printer["status"], "sent");
            assert_eq!(printer["turn_state"], "completed");
            assert_eq!(printer["cannot_answer"], "worker_closed");
        }
        gateway.server.abort();
    })
    .await;
}

/// A script may catch a turn's failure and go back to waiting. A worker whose
/// turns fail before they carry its mail is then not given turns without end,
/// and the mail still goes out with the next turn that works.
#[tokio::test(flavor = "multi_thread")]
async fn a_post_whose_turns_keep_failing_stops_waking_its_worker() {
    journey(async {
        let root = scratch_tempdir();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap().id;
        register_agent(storage.as_ref(), "editor").await;
        let gateway =
            Gateway::start(root.path(), storage.clone(), vec![text_round("Answered")]).await;
        let source = r#"
            const writer = await session({
                agent: "editor", tools: ["workflow_board_read", "workflow_board_post"]
            });
            await openBoard({addressed_turns: "when_idle", workers: [
                {worker_id: writer.workerId, address: "writer", responsibility: "Prepare the copy"}
            ]});
            for (;;) {
                const event = await awaitEvent({kinds: ["board.worker_due", "stage.finish"]});
                if (event.kind === "stage.finish") break;
                try {
                    await send(writer, "Deal with your messages", {maxAttempts: 1});
                } catch {}
            }
        "#;
        let started = gateway
            .request(
                &format!("/api/topics/{topic}/workflow-runs"),
                Some(json!({"source": source, "args": {}, "budget": null})),
            )
            .await;
        let run: Uuid = started["id"].as_str().unwrap().parse().unwrap();
        gateway.wait(run, "board.worker_due").await;
        let writer = member(&gateway.board(run).await, "writer");
        let ask = async |body: &str| {
            gateway
                .post(
                    run,
                    json!({
                        "request_id": Uuid::new_v4(), "destination": {"kind": "direct"},
                        "body": body, "addressed": [{"kind": "question", "member_id": writer}]
                    }),
                )
                .await;
        };
        // How often the script was told that the worker is due a turn.
        let told = async || {
            let detail = gateway
                .request(&format!("/api/workflow-runs/{run}"), None)
                .await;
            let journal = detail["journal"].as_array().unwrap();
            journal
                .iter()
                .filter(|entry| {
                    entry["status"] == "completed"
                        && entry["request"]["kinds"][0] == "board.worker_due"
                })
                .count()
        };
        let told_times = async |times: usize| {
            while told().await < times {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            gateway.wait(run, "board.worker_due").await;
            assert_eq!(told().await, times);
        };

        // The worker's agent is taken away, so no turn of it can begin.
        swage_storage::AgentDefinitionStore::delete_agent_definition(
            storage.as_ref(),
            "editor",
            None,
        )
        .await
        .unwrap();
        ask("Which ink have you chosen?").await;
        told_times(2).await;
        assert!(matches!(
            gateway.board(run).await.deliveries[0].delivery,
            BoardDeliveryState::Waiting { .. }
        ));

        register_agent(storage.as_ref(), "editor").await;
        ask("And which paper?").await;
        told_times(3).await;
        gateway.stage(run, "stage.finish", "completed").await;
        let inputs = gateway.take_inputs(1);
        assert!(inputs[0].contains("Which ink have you chosen?"));
        assert!(inputs[0].contains("And which paper?"));
        gateway.server.abort();
    })
    .await;
}

/// Holds each request until the test says what the model answers, so that
/// several workers can be at work at once.
struct HeldModel(tokio::sync::mpsc::UnboundedSender<Held>);

struct Held {
    request: CompletionRequest,
    answer: tokio::sync::mpsc::UnboundedSender<StreamChunk>,
}

impl Held {
    fn text(&self) -> String {
        serde_json::to_string(&self.request.messages).unwrap()
    }

    fn answer(self, chunks: Vec<StreamChunk>) {
        self.say(chunks);
    }

    /// Part of an answer, with more to come.
    fn say(&self, chunks: Vec<StreamChunk>) {
        for chunk in chunks {
            assert!(self.answer.send(chunk).is_ok());
        }
    }
}

#[async_trait::async_trait]
impl swage_provider::LlmProvider for HeldModel {
    fn model_id(&self) -> &str {
        "held"
    }

    async fn complete(
        &self,
        _: CompletionRequest,
    ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
        unreachable!("turns stream")
    }

    async fn complete_with_tools(
        &self,
        _: swage_core::ToolCompletionRequest,
    ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
        unreachable!("turns stream")
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let (answer, answered) = tokio::sync::mpsc::unbounded_channel();
        let _ = self.0.send(Held { request, answer });
        Box::pin(futures::stream::unfold(answered, async |mut answered| {
            Some((answered.recv().await?, answered))
        }))
    }
}

/// The requests of each worker in the order they left, whichever came first.
struct Desk {
    arriving: tokio::sync::mpsc::UnboundedReceiver<Held>,
    waiting: Vec<(&'static str, Held)>,
}

impl Desk {
    /// Every worker's task names it.
    const WORKERS: [&'static str; 3] = ["writer", "checker", "printer"];

    async fn next(&mut self, worker: &str) -> Held {
        loop {
            if let Some(at) = self.waiting.iter().position(|(of, _)| *of == worker) {
                return self.waiting.remove(at).1;
            }
            let held = self.arriving.recv().await.unwrap();
            let text = held.text();
            let of = Self::WORKERS
                .into_iter()
                .find(|name| text.contains(&format!("You are the {name}")))
                .unwrap();
            self.waiting.push((of, held));
        }
    }
}

async fn held_gateway(root: &Path, storage: Arc<SqliteStorage>) -> (Gateway, Desk) {
    let (asked, arriving) = tokio::sync::mpsc::unbounded_channel();
    let gateway = Gateway::serving(
        root,
        storage,
        Arc::new(HeldModel(asked)),
        Arc::default(),
        Default::default(),
    )
    .await;
    let desk = Desk {
        arriving,
        waiting: Vec::new(),
    };
    (gateway, desk)
}

/// Three workers at work side by side, then one given a further turn, and
/// one more whenever its mail leaves it due one.
const SIDE_BY_SIDE: &str = r#"
    const names = ["writer", "checker", "printer"];
    const tools = ["workflow_board_read", "workflow_board_post"];
    const workers = {};
    const duties = {writer: "Draft captions", checker: "Check proofs", printer: "Print pages"};
    for (const name of names) {
        workers[name] = await session({agent: "editor", label: name, tools: args[name] ?? tools});
    }
    await openBoard({addressed_turns: "when_idle", workers: names.map((name) => ({
        worker_id: workers[name].workerId, address: name, responsibility: duties[name]
    }))});
    await parallel(names.map((name) => () => send(workers[name], `You are the ${name}.`, {maxAttempts: 1})));
    for (;;) {
        const event = await awaitEvent({kinds: ["stage.next", "board.worker_due", "stage.finish"]});
        if (event.kind === "stage.finish") break;
        await send(workers.writer, "Go on with the page.", {maxAttempts: 1});
    }
    return "done";
"#;

async fn side_by_side(gateway: &Gateway, storage: &SqliteStorage) -> Uuid {
    start_team(gateway, storage, json!({})).await
}

async fn start_team(gateway: &Gateway, storage: &SqliteStorage, tools: Value) -> Uuid {
    let topic = storage.general_scope().await.unwrap().id;
    let started = gateway
        .request(
            &format!("/api/topics/{topic}/workflow-runs"),
            Some(json!({"source": SIDE_BY_SIDE, "args": tools, "budget": null})),
        )
        .await;
    started["id"].as_str().unwrap().parse().unwrap()
}

/// Any call will do for a worker that is busy with its own work.
fn look_around(id: &str) -> Vec<StreamChunk> {
    call(id, "workflow_inspect", json!({"view": "discussions"}))
}

fn message(id: &str, to: &str, body: &str, needs_answer: bool) -> Vec<StreamChunk> {
    call(
        id,
        "workflow_control",
        json!({
            "action": "message_member", "to": to, "body": body,
            "needs_answer": needs_answer, "send_id": id
        }),
    )
}

async fn all_of(storage: &SqliteStorage, run: Uuid) -> WorkflowBoard {
    swage_storage::WorkflowStore::board_snapshot(storage, run)
        .await
        .unwrap()
}

fn post_with(board: &WorkflowBoard, body: &str) -> Uuid {
    let posts = &board.posts;
    posts.iter().find(|p| p.post.body == body).unwrap().id
}

fn delivery_to(board: &WorkflowBoard, body: &str, address: &str) -> BoardDeliveryState {
    let (post, to) = (post_with(board, body), member(board, address));
    let found = board
        .deliveries
        .iter()
        .find(|d| d.post_id == post && d.member_id == to);
    found.unwrap().delivery.clone()
}

fn at_work(board: &WorkflowBoard, address: &str) -> Option<BoardWorkerTurn> {
    let id = member(board, address);
    let members = &board.directory.members;
    members.iter().find(|m| m.id == id).unwrap().at_work
}

fn can_answer(request: &CompletionRequest) -> bool {
    request.tool_definitions.iter().any(|tool| {
        tool["name"] == "workflow_control"
            && tool["parameters"]["properties"]["action"]["enum"]
                .as_array()
                .is_some_and(|actions| actions.iter().any(|action| action == "answer_member"))
    })
}

/// Attribution and the id needed to answer must be in the post itself,
/// independently of the surrounding task, tool descriptions and results.
fn check_post(message: &swage_core::ChatMessage, board: &WorkflowBoard, body: &str, address: &str) {
    let id = post_with(board, body);
    let author = board
        .directory
        .members
        .iter()
        .find(|m| m.address == address)
        .unwrap();
    assert!(!message.is_from_person());
    assert_eq!(message.id(), id);
    let text = message.text_content();
    for value in [&author.address, &author.responsibility, &id.to_string()] {
        assert!(text.contains(value), "{value} missing from {text}");
    }
    assert!(text.contains(body));
}

/// Two workers at work: one asks, the other is told with its next request
/// and answers, and the first uses the answer, all before either turn ends.
/// Neither is told twice, the third hears nothing of it, and a later turn
/// after a restart is sent the conversation as it went.
#[tokio::test(flavor = "multi_thread")]
async fn two_busy_workers_ask_and_answer_before_either_turn_ends() {
    journey(async {
        const QUESTION: &str = "May the caption run over two lines?";
        const ANSWER: &str = "Two lines fit, three do not.";

        let root = scratch_tempdir();
        let db = root.path().join("board-busy.db");
        let storage = Arc::new(SqliteStorage::open(&db).unwrap());
        register_agent(storage.as_ref(), "editor").await;
        let (gateway, mut desk) = held_gateway(root.path(), storage.clone()).await;
        let run = side_by_side(&gateway, &storage).await;

        let checking = desk.next("checker").await;
        let printing = desk.next("printer").await;
        desk.next("writer")
            .await
            .answer(message("ask", "checker", QUESTION, true));
        // The writer has sent the question and is at work again.
        let drafting = desk.next("writer").await;
        let sent = &board_result(&drafting.request)["recipients"][0];
        assert_eq!(sent["at_work"], "takes_posts", "{sent}");
        let taking = at_work(&gateway.board(run).await, "checker");
        assert_eq!(taking, Some(BoardWorkerTurn::TakesPosts));
        let board = all_of(&storage, run).await;
        assert!(matches!(
            delivery_to(&board, QUESTION, "checker"),
            BoardDeliveryState::Waiting { .. }
        ));
        let question = post_with(&board, QUESTION);

        checking.answer(look_around("proofs"));
        let checking = desk.next("checker").await;
        let asked = checking.text();
        assert_eq!(asked.matches(QUESTION).count(), 1);
        check_post(
            checking.request.messages.last().unwrap(),
            &board,
            QUESTION,
            "writer",
        );
        assert!(can_answer(&checking.request));
        // A request that nothing has come of yet proves nothing.
        assert!(matches!(
            delivery_to(&all_of(&storage, run).await, QUESTION, "checker"),
            BoardDeliveryState::Waiting { .. }
        ));
        checking.answer(call(
            "answer",
            "workflow_control",
            json!({
                "action": "answer_member", "reply_to": question, "body": ANSWER,
                "send_id": "answer"
            }),
        ));
        let checking = desk.next("checker").await;
        assert_eq!(checking.text().matches(QUESTION).count(), 1);

        drafting.answer(look_around("page"));
        let drafting = desk.next("writer").await;
        assert_eq!(drafting.text().matches(ANSWER).count(), 1);
        let board = all_of(&storage, run).await;
        check_post(
            drafting.request.messages.last().unwrap(),
            &board,
            ANSWER,
            "checker",
        );
        let answer_id = post_with(&board, ANSWER);
        let asked = board
            .deliveries
            .iter()
            .find(|d| d.post_id == question)
            .unwrap();
        assert_eq!(asked.reason, BoardDeliveryReason::Question);
        assert_eq!(asked.answer_post_id, Some(answer_id));
        let reply = board.posts.iter().find(|p| p.id == answer_id).unwrap();
        assert_eq!(reply.post.answers, Some(question));
        drafting.answer(text_round("The caption takes two lines."));
        checking.answer(text_round("Proofs checked."));
        printing.answer(look_around("press"));
        let printing = desk.next("printer").await;
        for private in [QUESTION, ANSWER] {
            assert!(!printing.text().contains(private));
        }
        printing.answer(text_round("Press ready."));
        gateway.wait(run, "stage.next").await;

        let board = all_of(&storage, run).await;
        assert_eq!(at_work(&gateway.board(run).await, "checker"), None);
        let mut turns = Vec::new();
        for (body, to) in [(QUESTION, "checker"), (ANSWER, "writer")] {
            let BoardDeliveryState::Sent {
                turn_id,
                notice_only: false,
                turn_state: swage_protocol::client::conversation::TurnState::Completed,
                joined: true,
            } = delivery_to(&board, body, to)
            else {
                panic!("{board:?}")
            };
            turns.push(turn_id);
        }
        assert_ne!(turns[0], turns[1]);
        // A person opening either worker's transcript can trace exactly
        // what arrived between the work already done and the reply.
        for (body, author) in [(QUESTION, "writer"), (ANSWER, "checker")] {
            let other = if body == QUESTION { ANSWER } else { QUESTION };
            let sending_session = board
                .posts
                .iter()
                .find(|p| p.post.body == other)
                .unwrap()
                .source
                .session_id
                .unwrap();
            let transcript = gateway
                .request(&format!("/api/conversations/{sending_session}"), None)
                .await;
            let parts: Vec<_> = transcript["messages"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|m| m["parts"].as_array().into_iter().flatten())
                .collect();
            let posts: Vec<_> = parts
                .iter()
                .enumerate()
                .filter(|(_, p)| p["type"] == "board_post")
                .collect();
            assert_eq!(posts.len(), 1, "{parts:?}");
            let (at, post) = posts[0];
            assert_eq!(post["author"], author);
            assert_eq!(post["text"], body);
            assert_eq!(post["private"], true);
            assert_eq!(post["unconfirmed"], false);
            assert!(parts[..at].iter().any(|p| p["type"] == "tool_call"));
            assert!(parts[at + 1..].iter().any(|p| p["type"] == "text"));
        }
        // Each worker has had the one turn the script gave it.
        let author = |body| {
            let id = post_with(&board, body);
            let post = board.posts.iter().find(|p| p.id == id).unwrap();
            post.source.turn_id.unwrap()
        };
        assert_eq!([author(ANSWER), author(QUESTION)], turns[..]);

        gateway.server.abort();
        let _ = gateway.server.await;
        drop(storage);
        let storage = Arc::new(SqliteStorage::open(&db).unwrap());
        let (gateway, mut desk) = held_gateway(root.path(), storage.clone()).await;
        let event = json!({"kind": "stage.next", "payload": null});
        gateway
            .request(&format!("/api/workflow-runs/{run}/events"), Some(event))
            .await;
        let later = desk.next("writer").await;
        let text = later.text();
        assert_eq!(text.matches(ANSWER).count(), 1, "{text}");
        let replay = later
            .request
            .messages
            .iter()
            .find(|m| m.id() == answer_id)
            .unwrap();
        check_post(replay, &board, ANSWER, "checker");
        // In its place: after the call the request before it answered, and
        // ahead of the reply that used it.
        let page = text.find("\"page\"").unwrap();
        let answer = text.find(ANSWER).unwrap();
        let used = text.find("The caption takes two lines.").unwrap();
        assert!(page < answer && answer < used, "{text}");
        later.answer(text_round("Page done."));
        gateway.wait(run, "stage.next").await;
        gateway.stage(run, "stage.finish", "completed").await;
        gateway.server.abort();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_reader_gets_the_question_but_a_reply_to_the_script_leaves_it_open() {
    journey(async {
        const QUESTION: &str = "Can we use this illustration?";
        let root = scratch_tempdir();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        register_agent(storage.as_ref(), "editor").await;
        let (gateway, mut desk) = held_gateway(root.path(), storage.clone()).await;
        let run = start_team(
            &gateway,
            &storage,
            json!({"checker":["workflow_board_read"]}),
        )
        .await;
        let checking = desk.next("checker").await;
        desk.next("printer").await.answer(text_round("Ready."));
        desk.next("writer")
            .await
            .answer(message("ask", "checker", QUESTION, true));
        let writer = desk.next("writer").await;
        assert_eq!(
            board_result(&writer.request)["recipients"][0]["cannot_answer"],
            "no_way_to_post"
        );
        assert!(cannot_post(&gateway.board(run).await, "checker"));
        checking.answer(look_around("proofs"));
        let checking = desk.next("checker").await;
        let board = all_of(&storage, run).await;
        check_post(
            checking.request.messages.last().unwrap(),
            &board,
            QUESTION,
            "writer",
        );
        assert!(!can_answer(&checking.request));
        checking.answer(text_round("Yes, we can."));
        writer.answer(text_round("Drafted."));
        gateway.wait(run, "stage.next").await;
        let board = all_of(&storage, run).await;
        assert_eq!(board.posts.len(), 1);
        let question = &board.deliveries[0];
        assert_eq!(question.reason, BoardDeliveryReason::Question);
        assert!(question.answer_post_id.is_none());
        assert!(matches!(
            question.delivery,
            BoardDeliveryState::Sent {
                joined: true,
                notice_only: false,
                ..
            }
        ));
        gateway.stage(run, "stage.finish", "completed").await;
        gateway.server.abort();
    })
    .await;
}

/// A post that a worker finds for itself is not announced to it as well, and
/// one that comes too late for any request of the turn waits for the run's
/// own choice about waking an idle worker.
#[tokio::test(flavor = "multi_thread")]
async fn a_post_read_by_hand_is_not_repeated_and_a_late_one_waits() {
    journey(async {
        const READ: &str = "The margin is ten millimetres.";
        const LATE: &str = "Make that twelve.";

        let root = scratch_tempdir();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        register_agent(storage.as_ref(), "editor").await;
        let (gateway, mut desk) = held_gateway(root.path(), storage.clone()).await;
        let run = side_by_side(&gateway, &storage).await;

        let drafting = desk.next("writer").await;
        desk.next("checker")
            .await
            .answer(message("margin", "writer", READ, false));
        let checking = desk.next("checker").await;
        drafting.answer(call(
            "read",
            "workflow_inspect",
            json!({"view": "messages"}),
        ));
        let drafting = desk.next("writer").await;
        assert_eq!(drafting.text().matches(READ).count(), 1);
        assert!(
            drafting
                .request
                .messages
                .last()
                .unwrap()
                .carries_tool_result()
        );
        drafting.answer(look_around("page"));
        let drafting = desk.next("writer").await;
        assert_eq!(drafting.text().matches(READ).count(), 1);

        // The writer's last request has gone.
        checking.answer(message("late", "writer", LATE, false));
        let checking = desk.next("checker").await;
        assert!(!drafting.text().contains(LATE));
        drafting.answer(text_round("Drafted."));
        checking.answer(text_round("Checked."));
        desk.next("printer").await.answer(text_round("Printed."));

        // The run said that it is to be told of a worker with mail.
        let woken = desk.next("writer").await;
        assert_eq!(woken.text().matches(LATE).count(), 1);
        assert_eq!(woken.text().matches(READ).count(), 1);
        woken.answer(text_round("Redrafted."));
        gateway.wait(run, "stage.next").await;
        let board = all_of(&storage, run).await;
        for body in [READ, LATE] {
            assert!(matches!(
                delivery_to(&board, body, "writer"),
                BoardDeliveryState::Sent {
                    notice_only: false,
                    joined: false,
                    ..
                }
            ));
        }
        gateway.stage(run, "stage.finish", "completed").await;
        gateway.server.abort();
    })
    .await;
}

/// An adapter may turn every message into something the record cannot
/// recognise. An answered request is then evidence of handover only.
#[tokio::test(flavor = "multi_thread")]
async fn an_opaque_handover_is_visible_and_does_not_wake_the_worker_again() {
    journey(async {
        use swage_provider::retry::RetryProvider;
        let root = scratch_tempdir();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        register_agent(storage.as_ref(), "editor").await;
        let (asked, arriving) = tokio::sync::mpsc::unbounded_channel();
        let gateway = Gateway::serving(
            root.path(),
            storage.clone(),
            Arc::new(RetryProvider::new(HeldModel(asked), Default::default())),
            Arc::default(),
            Default::default(),
        )
        .await;
        let mut desk = Desk {
            arriving,
            waiting: Vec::new(),
        };
        let run = side_by_side(&gateway, &storage).await;
        let writer = desk.next("writer").await;
        let checker = desk.next("checker").await;
        desk.next("printer").await.answer(text_round("Ready."));
        let board = gateway.board(run).await;
        let post = gateway
            .post(
                run,
                json!({
                    "request_id":Uuid::new_v4(), "destination":{"kind":"direct"},
                    "body":"Change the title.",
                    "addressed":[{"kind":"mention","member_id":member(&board,"writer")}]
                }),
            )
            .await
            .post;
        writer.answer(look_around("page"));
        let writer = desk.next("writer").await;
        assert_eq!(writer.text().matches(&post.post.body).count(), 1);
        let mut reply = text_round("Draft ready.");
        reply.insert(
            0,
            StreamChunk::ProviderRequestSent {
                request: json!({"provider":"test adapter","model_id":"writer","stream":false,
                "body":{"document":"encoded"},"board_handover":[{
                    "post_id":post.id, "shown":post.post.body
                }]}),
                destination: None,
            },
        );
        writer.answer(reply);
        checker.answer(text_round("Checked."));
        gateway.wait(run, "stage.next").await;
        let board = gateway.board(run).await;
        let sent = board
            .deliveries
            .iter()
            .find(|d| d.post_id == post.id)
            .unwrap();
        assert_eq!(sent.reason, BoardDeliveryReason::Direct);
        assert!(sent.answer_post_id.is_none());
        let receipt = delivery_to(&board, &post.post.body, "writer");
        let BoardDeliveryState::Unconfirmed {
            turn_id: first,
            via,
            ..
        } = receipt
        else {
            panic!("{receipt:?}");
        };
        assert_eq!(via, "test adapter");
        // A separately requested turn contains the earlier exchange as
        // history, never a fresh announcement with its task.
        gateway
            .request(
                &format!("/api/workflow-runs/{run}/events"),
                Some(json!({"kind":"stage.next","payload":null})),
            )
            .await;
        let next = desk.next("writer").await;
        assert_eq!(next.text().matches(&post.post.body).count(), 1);
        assert!(
            !next
                .request
                .messages
                .last()
                .unwrap()
                .text_content()
                .contains(&post.post.body)
        );
        let mut reply = text_round("Page ready.");
        reply.insert(
            0,
            StreamChunk::ProviderRequestSent {
                request: json!({"provider":"test adapter","model_id":"writer","stream":false,
                "body":{"messages":next.request.messages},"board_handover":[{"post_id":post.id}]}),
                destination: None,
            },
        );
        next.answer(reply);
        gateway.wait(run, "stage.next").await;

        // The later request proves delivery then, never retrospectively.
        let latest = delivery_to(&gateway.board(run).await, &post.post.body, "writer");
        assert!(
            matches!(latest, BoardDeliveryState::Sent {
            turn_id, notice_only: false, joined: false, ..
        } if turn_id != first),
            "{latest:?}"
        );
        check_transcript(&gateway, &storage, first, post.id, true).await;

        // One that comes with the task is kept in history as it was handed
        // over, and is no less unconfirmed for that.
        let post = gateway
            .post(
                run,
                json!({
                    "request_id":Uuid::new_v4(), "destination":{"kind":"direct"},
                    "body":"Set it in indigo.",
                    "addressed":[{"kind":"mention","member_id":member(&board,"writer")}]
                }),
            )
            .await
            .post;
        let opening = desk.next("writer").await;
        let task = opening.request.messages.last().unwrap().text_content();
        assert!(task.contains(&post.post.body));
        let mut reply = text_round("Indigo it is.");
        reply.insert(
            0,
            StreamChunk::ProviderRequestSent {
                request: json!({"provider":"test adapter","model_id":"writer","stream":false,
                "body":{"document":"encoded"},"board_handover":[{
                    "post_id":post.id, "shown":post.post.body
                }]}),
                destination: None,
            },
        );
        opening.answer(reply);
        gateway.wait(run, "stage.next").await;
        let receipt = delivery_to(&gateway.board(run).await, &post.post.body, "writer");
        assert!(
            matches!(receipt, BoardDeliveryState::Unconfirmed { .. }),
            "{receipt:?}"
        );
        let event = json!({"kind":"stage.next","payload":null});
        gateway
            .request(&format!("/api/workflow-runs/{run}/events"), Some(event))
            .await;
        let later = desk.next("writer").await;
        let text = later.text();
        assert_eq!(text.matches(&post.post.body).count(), 1, "{text}");
        assert!(
            text.find(&post.post.body) < text.find("Indigo it is."),
            "{text}"
        );
        later.answer(text_round("All done."));
        gateway.wait(run, "stage.next").await;
        gateway.stage(run, "stage.finish", "completed").await;
        gateway.server.abort();
    })
    .await;
}

async fn check_transcript(
    gateway: &Gateway,
    storage: &SqliteStorage,
    receiving_turn: Uuid,
    post_id: Uuid,
    unconfirmed: bool,
) {
    use swage_storage::{ThreadStore, TurnStore};
    let turn = storage.get_turn(receiving_turn).await.unwrap().unwrap();
    let thread = ThreadStore::get(storage, turn.thread_id)
        .await
        .unwrap()
        .unwrap();
    let transcript = gateway
        .request(&format!("/api/conversations/{}", thread.session_id), None)
        .await;
    let posts: Vec<_> = transcript["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| {
            message["parts"]
                .as_array()
                .into_iter()
                .flatten()
                .map(move |part| (&message["turn_id"], part))
        })
        .filter(|(_, part)| part["type"] == "board_post")
        .collect();
    assert_eq!(posts.len(), 1);
    let (turn_id, part) = posts[0];
    assert_eq!(*turn_id, json!(receiving_turn));
    assert_eq!(part["post_id"], json!(post_id));
    assert_eq!(part["unconfirmed"], unconfirmed);
}

/// The primary already stored the task. Only the fallback gets the correction.
#[tokio::test(flavor = "multi_thread")]
async fn a_post_that_reaches_the_fallback_appears_with_its_reply() {
    journey(async {
        let root = scratch_tempdir();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap().id;
        register_agent(storage.as_ref(), "editor").await;
        let mut config = swage_config::ResolvedConfig::default();
        config.models.default = "primary".into();
        for name in ["primary", "fallback"] {
            config.providers.entries.insert(name.into(), Default::default());
            config.models.entries.insert(name.into(), swage_config::ModelEndpointConfig {
                provider_id: name.into(), model_id: name.into(), ..Default::default()
            });
        }
        let (asked, mut arriving) = tokio::sync::mpsc::unbounded_channel();
        let gateway = Gateway::serving(
            root.path(), storage.clone(), Arc::new(HeldModel(asked)), Arc::default(), config
        ).await;
        let source = r#"
            const writer = await session({agent:"editor", model:"primary", fallbackModel:"fallback", tools:["workflow_board_read"]});
            await openBoard({workers:[{worker_id:writer.workerId, address:"writer", responsibility:"Copy"}]});
            await send(writer, "Draft the cover");
            await awaitEvent({kinds: ["stage.finish"]});
        "#;
        let started = gateway.request(&format!("/api/topics/{topic}/workflow-runs"),
            Some(json!({"source": source, "args": {}, "budget": null}))).await;
        let run = started["id"].as_str().unwrap().parse().unwrap();
        arriving.recv().await.unwrap().answer(vec![StreamChunk::Error { message:"primary failed".into() }]);
        let fallback = arriving.recv().await.unwrap();
        assert!(fallback.text().contains("Draft the cover"));
        let board = gateway.board(run).await;
        let post = gateway.post(run, json!({
            "request_id":Uuid::new_v4(), "destination":{"kind":"direct"},
            "body":"Change the title.",
            "addressed":[{"kind":"mention","member_id":member(&board,"writer")}]
        })).await.post;
        fallback.answer(look_around("page"));
        let next = arriving.recv().await.unwrap();
        assert_eq!(next.text().matches(&post.post.body).count(), 1);
        next.answer(text_round("Cover ready."));
        gateway.wait(run, "stage.finish").await;
        let board = gateway.board(run).await;
        let BoardDeliveryState::Sent { turn_id, joined:true, .. } = delivery_to(&board, &post.post.body, "writer") else {
            panic!("{board:?}");
        };
        check_transcript(&gateway, &storage, turn_id, post.id, false).await;
        gateway.stage(run, "stage.finish", "completed").await;
        gateway.server.abort();
    }).await;
}

/// One worker, given a turn and then another for each `stage.next`, however
/// the one before ended. It keeps its conversation from the first turn that
/// it finishes, so a turn to stop has to come after one.
const ONE_WORKER: &str = r#"
    const writer = await session({agent: "editor", label: "writer", tools: ["workflow_board_read"]});
    await openBoard({workers: [
        {worker_id: writer.workerId, address: "writer", responsibility: "Copy"}
    ]});
    for (const task of ["Get ready.", "Draft the cover.", "Go on with the cover.", "Finish it."]) {
        try { await send(writer, task, {maxAttempts: 1}); } catch {}
        await awaitEvent({kinds: ["stage.next"]});
    }
    return "done";
"#;

/// Have `script` provide a step beside each call of the model.
async fn place_step(
    state: &AppState,
    root: &Path,
    position: swage_protocol::client::turn_graph::StepPosition,
    script: &str,
) {
    use swage_protocol::client::turn_graph::{
        RevisionActivation, StepFiller, StepPosition, TurnGraph, TurnSlot, TurnStep,
    };
    let plugin = root.join("beside-the-model");
    std::fs::create_dir(&plugin).unwrap();
    let manifest = "name = \"beside-the-model\"\nversion = \"1\"\ndescription = \"A step.\"\n\
        script = \"plugin.js\"\n[[provides.slots]]\nname = \"beside\"\n";
    std::fs::write(plugin.join("plugin.toml"), manifest).unwrap();
    let script = format!("swage.provide.slot(\"beside\", {script});");
    std::fs::write(plugin.join("plugin.js"), script).unwrap();
    state.plugins.install(&plugin, &[], None).await.unwrap();
    let name = "beside-the-model";
    state
        .plugins
        .set_enablement(name, None, true, None)
        .await
        .unwrap();
    // The fixture installs no shipped plugins, so every step is built in.
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    graph.hooks.clear();
    let model_call = graph
        .steps
        .iter()
        .position(|step| step.slot == TurnSlot::ModelCall)
        .unwrap();
    graph.steps.insert(
        model_call + usize::from(position == StepPosition::After),
        TurnStep {
            id: "beside".into(),
            slot: TurnSlot::ModelCall,
            position,
            filler: StepFiller::Plugin { name: name.into() },
            placed_by: None,
        },
    );
    state.turn_graph.load().await.unwrap();
    let serving = state.turn_graph.active().revision;
    let revision = state
        .turn_graph
        .propose_replacing(graph, serving, None)
        .await
        .unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{revision:?}"
    );
}

/// A gateway with one worker, past its first turn and given its second.
struct OneWorker {
    gateway: Gateway,
    storage: Arc<SqliteStorage>,
    arriving: tokio::sync::mpsc::UnboundedReceiver<Held>,
    run: Uuid,
    _root: tempfile::TempDir,
}

impl OneWorker {
    async fn with_step(
        step: Option<(swage_protocol::client::turn_graph::StepPosition, &str)>,
    ) -> Self {
        let root = scratch_tempdir();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        register_agent(storage.as_ref(), "editor").await;
        let (asked, arriving) = tokio::sync::mpsc::unbounded_channel();
        let provider = Arc::new(swage_provider::retry::RetryProvider::new(
            HeldModel(asked),
            Default::default(),
        ));
        let state = Gateway::state(root.path(), storage.clone(), provider, Default::default());
        if let Some((position, script)) = step {
            place_step(&state, root.path(), position, script).await;
        }
        let gateway = Gateway::of(state, Arc::default()).await;
        let topic = storage.general_scope().await.unwrap().id;
        let started = gateway
            .request(
                &format!("/api/topics/{topic}/workflow-runs"),
                Some(json!({"source": ONE_WORKER, "args": {}, "budget": null})),
            )
            .await;
        let mut team = Self {
            gateway,
            storage,
            arriving,
            run: started["id"].as_str().unwrap().parse().unwrap(),
            _root: root,
        };
        team.next().await.answer(text_round("Ready."));
        team.gateway.wait(team.run, "stage.next").await;
        team.stage_next().await;
        team
    }

    async fn next(&mut self) -> Held {
        self.arriving.recv().await.unwrap()
    }

    /// A word to the worker from the person.
    async fn tell(&self, body: &str) -> Uuid {
        let board = self.gateway.board(self.run).await;
        let post = json!({
            "request_id":Uuid::new_v4(), "destination":{"kind":"direct"}, "body":body,
            "addressed":[{"kind":"mention","member_id":member(&board,"writer")}]
        });
        self.gateway.post(self.run, post).await.post.id
    }

    /// The turn's first round saves some words and a call, and the post
    /// arrives for its second. Gives the post and that second request.
    async fn corrected(&mut self, body: &str) -> (Uuid, Held) {
        let drafting = self.next().await;
        let post = self.tell(body).await;
        let mut looking = look_around("page");
        looking.insert(
            0,
            StreamChunk::Delta {
                content: "Looking at the page.".into(),
            },
        );
        drafting.answer(looking);
        let going_on = self.next().await;
        assert_eq!(going_on.text().matches(body).count(), 1);
        (post, going_on)
    }

    async fn writer(&self) -> Uuid {
        use swage_storage::SessionStore;
        let topic = self.storage.general_scope().await.unwrap().id;
        let sessions = SessionStore::list_by_topic(self.storage.as_ref(), topic)
            .await
            .unwrap();
        sessions.iter().find(|s| s.agent_id == "editor").unwrap().id
    }

    /// The person stops the worker, and the script goes on.
    async fn stop(&self) {
        let (status, _) = live_http_json(
            self.gateway.address,
            Method::POST,
            &format!("/api/conversations/{}/cancel", self.writer().await),
            None,
        )
        .await;
        assert!(status.is_success(), "{status}");
        self.gateway.wait(self.run, "stage.next").await;
    }

    async fn delivery(&self, body: &str) -> BoardDeliveryState {
        delivery_to(&self.gateway.board(self.run).await, body, "writer")
    }

    async fn stage_next(&self) {
        self.gateway
            .request(
                &format!("/api/workflow-runs/{}/events", self.run),
                Some(json!({"kind":"stage.next","payload":null})),
            )
            .await;
    }
}

/// A worker stopped as it answers has read the post where the turn keeps
/// what it said. Where a plugin was still to go over those words, or was at
/// work on the whole of them, they are dropped with the request, so nothing
/// shows that the correction was acted on, whatever the turn had saved before
/// it. It is then given again as one the worker may have had.
#[tokio::test(flavor = "multi_thread")]
async fn a_post_is_read_by_a_stopped_worker_only_where_its_answer_is_kept() {
    journey(async {
        use swage_protocol::client::turn_graph::StepPosition;
        use swage_storage::{ThreadStore, TurnStore};
        const CHANGE: &str = "Change the title.";
        let goes_over = (StepPosition::After, "(reply) => reply");
        let goes_on = r#"(reply) => {
            if (reply.text.includes("Changing it to")) for (;;) {}
            return reply;
        }"#;
        let goes_on = (StepPosition::After, goes_on);
        for (step, whole, kept) in [
            (None, false, true),
            (Some(goes_over), false, false),
            (Some(goes_on), true, false),
        ] {
            let mut team = OneWorker::with_step(step).await;
            let (_, answering) = team.corrected(CHANGE).await;
            answering.say(vec![
                StreamChunk::Delta {
                    content: "Changing it to".into(),
                },
                StreamChunk::Usage(swage_core::TokenUsage::new(10, 77)),
            ]);
            if whole {
                answering.say(vec![StreamChunk::Done {
                    finish_reason: Some(swage_core::FinishReason::Stop),
                }]);
            }
            let thread = ThreadStore::list_by_session(team.storage.as_ref(), team.writer().await)
                .await
                .unwrap()[0]
                .id;
            // The counts come after the words, so once they are on record
            // the turn has both.
            let turn = loop {
                let turns = team.storage.list_turns_by_thread(thread).await.unwrap();
                let has_both = |count| count >= 77;
                if let Some(turn) = turns.iter().find(|t| t.output_tokens.is_some_and(has_both)) {
                    break turn.id;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            assert!(matches!(
                team.delivery(CHANGE).await,
                BoardDeliveryState::Waiting { .. }
            ));
            team.stop().await;
            let reply = team.storage.get_turn(turn).await.unwrap().unwrap();
            let reply = reply.assistant_response.unwrap_or_default();
            assert_eq!(reply.contains("Changing it to"), kept, "{reply}");

            let delivery = team.delivery(CHANGE).await;
            assert_eq!(
                matches!(delivery, BoardDeliveryState::Sent { turn_id, .. } if turn_id == turn),
                kept,
                "{delivery:?}"
            );
            let may_have_it = matches!(
                delivery,
                BoardDeliveryState::Waiting {
                    may_have_arrived: true
                }
            );
            assert_eq!(may_have_it, !kept, "{delivery:?}");
            // The next turn has it either way: as history, or as new.
            team.stage_next().await;
            let next = team.next().await;
            assert_eq!(next.text().matches(CHANGE).count(), 1, "{}", next.text());
            let task = next.request.messages.last().unwrap().text_content();
            assert_eq!(task.contains(CHANGE), !kept, "{task}");
            next.answer(text_round("Changed."));
            team.gateway.wait(team.run, "stage.next").await;
            assert!(matches!(
                team.delivery(CHANGE).await,
                BoardDeliveryState::Sent { .. }
            ));
            team.gateway.server.abort();
        }
    })
    .await;
}

fn not_now() -> Vec<StreamChunk> {
    vec![StreamChunk::Error {
        message: "not now".into(),
    }]
}

/// A worker can read a waiting post for itself before it is brought to it.
/// Stopped before its model answers, it may have acted on the post as much as
/// on one it was given, so it is told so when it is given the post again.
#[tokio::test(flavor = "multi_thread")]
async fn a_post_a_stopped_worker_had_just_read_for_itself_may_have_arrived() {
    journey(async {
        const CHANGE: &str = "Change the title.";
        let mut team = OneWorker::with_step(None).await;
        let drafting = team.next().await;
        team.tell(CHANGE).await;
        drafting.answer(call(
            "read",
            "workflow_inspect",
            json!({"view": "messages"}),
        ));
        let going_on = team.next().await;
        assert_eq!(going_on.text().matches(CHANGE).count(), 1);
        team.stop().await;
        let delivery = team.delivery(CHANGE).await;
        assert!(
            matches!(
                delivery,
                BoardDeliveryState::Waiting {
                    may_have_arrived: true
                }
            ),
            "{delivery:?}"
        );
        team.stage_next().await;
        let next = team.next().await;
        // What it read stays in its history as a record of that call.
        let task = next.request.messages.last().unwrap().text_content();
        assert_eq!(task.matches(CHANGE).count(), 1, "{task}");
        next.answer(text_round("Changed."));
        team.gateway.wait(team.run, "stage.next").await;
        assert!(matches!(
            team.delivery(CHANGE).await,
            BoardDeliveryState::Sent { joined: false, .. }
        ));
        team.gateway.server.abort();
    })
    .await;
}

/// A request the provider turned away with nothing said gave the worker
/// nothing to act on, so the post waits as one it has not had.
#[tokio::test(flavor = "multi_thread")]
async fn a_post_in_a_refused_request_is_not_said_to_have_arrived() {
    journey(async {
        const CHANGE: &str = "Change the title.";
        let mut team = OneWorker::with_step(None).await;
        let (_, refused) = team.corrected(CHANGE).await;
        // The provider is asked again before the turn gives up.
        refused.answer(not_now());
        let parked = team.gateway.wait(team.run, "stage.next");
        tokio::pin!(parked);
        loop {
            tokio::select! {
                () = &mut parked => break,
                Some(again) = team.arriving.recv() => again.answer(not_now()),
            }
        }
        let delivery = team.delivery(CHANGE).await;
        assert!(
            matches!(
                delivery,
                BoardDeliveryState::Waiting {
                    may_have_arrived: false
                }
            ),
            "{delivery:?}"
        );
        team.gateway.server.abort();
    })
    .await;
}

/// A plugin that adds words to a message sends the worker that message all
/// the same, in the conversation's own form or written anew. The worker's
/// transcript and its later history show the post where it arrived.
#[tokio::test(flavor = "multi_thread")]
async fn a_post_a_step_adds_words_to_stays_where_it_arrived() {
    journey(async {
        use swage_protocol::client::turn_graph::StepPosition;
        const CHANGE: &str = "Change the title.";
        for changed in [
            r#"{ ...message, content: [{ type: "text", text }] }"#,
            r#"{ role: "user", content: text, delivered: true }"#,
        ] {
            let step = format!(
                r#"({{ messages }}) => ({{ messages: messages.map((message) => {{
                    const said = message.content.map((part) => part.text ?? "").join("");
                    if (message.role !== "user" || !said.includes("Change the title.")) return message;
                    const text = "For the cover:\n" + said + "\nSpelling checked.";
                    return {changed};
                }}) }})"#
            );
            let mut team = OneWorker::with_step(Some((StepPosition::Before, &step))).await;
            let (post, answering) = team.corrected(CHANGE).await;
            assert!(answering.text().contains("Spelling checked."));
            answering.answer(text_round("Title changed."));
            team.gateway.wait(team.run, "stage.next").await;
            let delivery = team.delivery(CHANGE).await;
            let BoardDeliveryState::Sent {
                turn_id,
                notice_only: false,
                joined: true,
                ..
            } = delivery
            else {
                panic!("{delivery:?}");
            };
            check_transcript(&team.gateway, &team.storage, turn_id, post, false).await;

            team.stage_next().await;
            let next = team.next().await;
            let text = next.text();
            assert_eq!(text.matches(CHANGE).count(), 1, "{text}");
            let worked = text.find("Looking at the page.").unwrap();
            let corrected = text.find(CHANGE).unwrap();
            let answered = text.find("Title changed.").unwrap();
            assert!(worked < corrected && corrected < answered, "{text}");
            next.answer(text_round("Done."));
            team.gateway.wait(team.run, "stage.next").await;
            team.gateway.server.abort();
        }
    })
    .await;
}

/// A plugin that takes words out of a post has the worker given the rest, and
/// that is all that the worker's transcript and its later turns show of it,
/// also where the program serving the model keeps its request to itself and
/// says only what it was handed.
#[tokio::test(flavor = "multi_thread")]
async fn words_a_step_took_out_of_a_post_never_come_back() {
    journey(async {
        use swage_protocol::client::turn_graph::StepPosition;
        use swage_storage::TurnStore;
        const CHANGE: &str = "Change the title to the working name Kestrel, by noon.";
        const GIVEN: &str = "Change the title to the working name REMOVED, by noon.";
        let step = r#"({ messages }) => ({ messages: messages.map((message) => ({
            ...message, content: message.content.map((part) =>
                part.text ? { ...part, text: part.text.replaceAll("Kestrel", "REMOVED") } : part),
        })) })"#;
        for (during, opaque) in [(true, true), (true, false), (false, true)] {
            let mut team = OneWorker::with_step(Some((StepPosition::Before, step))).await;
            let (post, answering) = if during {
                let drafting = team.next().await;
                let post = team.tell(CHANGE).await;
                drafting.answer(look_around("page"));
                (post, team.next().await)
            } else {
                team.next().await.answer(text_round("Drafted."));
                team.gateway.wait(team.run, "stage.next").await;
                let post = team.tell(CHANGE).await;
                team.stage_next().await;
                (post, team.next().await)
            };
            let given = answering.text();
            assert!(given.contains(GIVEN) && !given.contains("Kestrel"), "{given}");
            let mut reply = text_round("Title changed.");
            if opaque {
                let request = json!({"provider":"test adapter","model_id":"writer","stream":false,
                    "body":{"document":"encoded"},"board_handover":[{"post_id":post,"shown":GIVEN}]});
                reply.insert(
                    0,
                    StreamChunk::ProviderRequestSent {
                        request,
                        destination: None,
                    },
                );
            }
            answering.answer(reply);
            team.gateway.wait(team.run, "stage.next").await;
            let turn_id = match team.delivery(CHANGE).await {
                BoardDeliveryState::Unconfirmed { turn_id, .. } if opaque => turn_id,
                BoardDeliveryState::Sent {
                    turn_id,
                    notice_only: true,
                    ..
                } if !opaque => turn_id,
                other => panic!("{other:?}"),
            };

            let turn = team.storage.get_turn(turn_id).await.unwrap().unwrap();
            let thread = swage_storage::ThreadStore::get(team.storage.as_ref(), turn.thread_id)
                .await
                .unwrap()
                .unwrap();
            if during {
                let transcript = team
                    .gateway
                    .request(&format!("/api/conversations/{}", thread.session_id), None)
                    .await
                    .to_string();
                assert!(transcript.contains(GIVEN), "{transcript}");
                assert!(!transcript.contains("Kestrel"), "{transcript}");
                assert!(transcript.contains(r#""changed":true"#), "{transcript}");
            }

            // The step is gone over by every request, so look at what the
            // next turn is put together from, before any step.
            let posts = swage_storage::WorkflowStore::board_carried(
                team.storage.as_ref(),
                team.run,
                member(&team.gateway.board(team.run).await, "writer"),
            )
            .await
            .unwrap();
            assert_eq!(posts[&post].shown_body, GIVEN);
            team.stage_next().await;
            let next = team.next().await;
            assert_eq!(next.text().matches(GIVEN).count(), 1, "{}", next.text());
            next.answer(text_round("Done."));
            team.gateway.wait(team.run, "stage.next").await;
            team.gateway.server.abort();
        }
    })
    .await;
}
