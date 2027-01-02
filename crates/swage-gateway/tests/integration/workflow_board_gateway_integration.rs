#![allow(clippy::unwrap_used)]

use std::{
    net::SocketAddr,
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use reqwest::Method;
use serde_json::{Value, json};
use swage_core::{
    CompletionRequest, CompletionResponse, FinishReason, ProviderError, StreamChunk,
    ToolCompletionRequest, ToolCompletionResponse,
};
use swage_gateway::{
    server::build_router,
    state::AppState,
    tool::{Tool, ToolDispatcher, workflow_run::WorkflowRunTool, workflows},
};
use swage_protocol::client::workflow::board::{
    BoardDelivery, BoardDeliveryState, BoardReceipt, WorkflowBoard,
};
use swage_provider::LlmProvider;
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
        Self::with_provider(root, storage, Arc::new(provider), requests, config).await
    }

    async fn with_provider(
        root: &Path,
        storage: Arc<SqliteStorage>,
        provider: Arc<dyn LlmProvider>,
        requests: Arc<Mutex<Vec<CompletionRequest>>>,
        config: swage_config::ResolvedConfig,
    ) -> Self {
        let state = AppState::new_with_config_root(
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
        );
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
        assert!(!review.contains("workflow_inspect") && !review.contains("workflow_control"));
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
        assert!(!input.contains("workflow_inspect"));
        assert!(!input.contains("workflow_control"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn when_idle_question_wakes_worker_once_and_unanswered_request_survives_restart() {
    use swage_protocol::client::workflow::board::{
        AddressedTurns, BoardDeliveryReason, BoardDestination,
    };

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
                turn_failed: false,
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
        assert!(matches!(dm_delivery.delivery, BoardDeliveryState::Waiting));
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
                !matches!(delivery.delivery, BoardDeliveryState::Waiting),
                "{delivery:?}"
            );
        }
        let checked = all
            .deliveries
            .iter()
            .find(|d| d.post_id == between)
            .unwrap();
        assert!(checked.answer_post_id.is_some());
        gateway.stage(run, "stage.finish", "completed").await;
        gateway.server.abort();
    })
    .await;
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
            let results = |index: usize| {
                let messages = &requests[index].messages;
                serde_json::to_string(messages.last().unwrap()).unwrap()
            };
            assert!(results(1).contains("cannot_answer"), "{}", results(1));
            assert!(!results(2).contains("cannot_answer"), "{}", results(2));
        }
        let read = gateway.stage(run, "stage.read", "stage.finish").await;
        assert_eq!(told(&read), [false, true, false]);
        let requests = gateway.requests.lock().unwrap();
        let input = serde_json::to_string(&requests[3].messages).unwrap();
        assert!(input.contains("Do two lines fit?"), "{input}");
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
            BoardDeliveryState::Waiting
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

/// `@research` answers with its agent's reply and saves findings beside it.
/// The second piece of work waits for its cue before it calls an agent, so a
/// test can stop the gateway or the run with that work outstanding.
const RESEARCH_SCRIPT: &str = r##"
    const writer = await session({
        agent: "editor", label: "writer", tools: ["workflow_board_read", "workflow_board_post"]
    });
    await openBoard({
        workers: [
            {worker_id: writer.workerId, address: "writer", responsibility: "Prepare the copy"}
        ],
        specialists: [{
            address: "@research",
            responsibility: "Looks into how others do it",
            run: async ({task}) => {
                if (task === "Second") await awaitEvent({kinds: ["stage.second"]});
                const call = agentStart(`Research: ${task}`, {agent: "editor", maxAttempts: 1});
                return {
                    summary: await call.result,
                    findings: `# Sources for ${task}`,
                    session: call.session,
                };
            },
        }],
    });
    await openDiscussion({title: "Parser", body: "Which one?", followers: ["writer"]});
    const next = await awaitEvent({kinds: ["stage.write", "stage.return"]});
    if (next.kind === "stage.return") return "done";
    await send(writer, "Write the page", {maxAttempts: 1});
    await awaitEvent({kinds: ["stage.finish"]});
    await close(writer);
    return "done";
"##;

impl Gateway {
    async fn research(&self, topic: Uuid) -> (Uuid, Uuid) {
        let started = self
            .request(
                &format!("/api/topics/{topic}/workflow-runs"),
                Some(json!({"source": RESEARCH_SCRIPT, "args": {}, "budget": null})),
            )
            .await;
        let run = started["id"].as_str().unwrap().parse().unwrap();
        self.wait(run, "stage.write").await;
        (run, self.board(run).await.posts[0].id)
    }

    async fn ask_research(&self, run: Uuid, discussion: Uuid, task: &str) -> Uuid {
        let research = member(&self.board(run).await, "research");
        let mut request = reply(discussion, "Could you look into this?");
        request["addressed"] = json!([{"kind": "specialist", "member_id": research, "task": task}]);
        self.post(run, request).await.post.id
    }

    async fn wait_working(&self, run: Uuid, request: Uuid) {
        loop {
            let board = self.board(run).await;
            match &asked_of_research(&board, request).delivery {
                BoardDeliveryState::Working { .. } => return,
                BoardDeliveryState::Waiting => {}
                other => panic!("the work did not begin: {other:?}"),
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The answer to a request, once there is one.
    async fn answer(&self, run: Uuid, request: Uuid) -> Uuid {
        loop {
            let board = self.board(run).await;
            let asked = asked_of_research(&board, request);
            if let Some(answer) = asked.answer_post_id {
                return answer;
            }
            assert!(
                !matches!(asked.delivery, BoardDeliveryState::Missed { .. }),
                "{:?}",
                asked.delivery
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn asked_of_research(board: &WorkflowBoard, request: Uuid) -> &BoardDelivery {
    let research = member(board, "research");
    board
        .deliveries
        .iter()
        .find(|d| d.post_id == request && d.member_id == research)
        .unwrap()
}

/// Work asked of a specialist is done once and its findings stay for
/// everyone, across a restart that catches a second piece of work under way
/// and while a colleague goes on with their own.
#[tokio::test(flavor = "multi_thread")]
async fn a_specialist_brings_findings_back_once_while_the_team_works() {
    journey(async {
        const FIRST: &str = "Two are worth a look.";
        const SECOND: &str = "The second one settles it.";

        let root = scratch_tempdir();
        let db = root.path().join("board-specialist.db");
        let storage = Arc::new(SqliteStorage::open(&db).unwrap());
        let topic = storage.general_scope().await.unwrap().id;
        register_agent(storage.as_ref(), "editor").await;
        let gateway = Gateway::start(root.path(), storage.clone(), vec![text_round(FIRST)]).await;
        let (run, discussion) = gateway.research(topic).await;
        gateway
            .post(run, reply(discussion, "> @research look into this"))
            .await;
        let first = gateway.ask_research(run, discussion, "First").await;
        let answer = gateway.answer(run, first).await;
        let second = gateway.ask_research(run, discussion, "Second").await;
        gateway.wait(run, "stage.second").await;
        assert_eq!(gateway.requests.lock().unwrap().len(), 1);
        // Nobody can start work by posting the board's own event.
        let research = member(&gateway.board(run).await, "research");
        let (status, _) = live_http_json(
            gateway.address,
            Method::POST,
            &format!("/api/workflow-runs/{run}/events"),
            Some(json!({
                "kind": "board.specialist_requested",
                "payload": {"post_id": second, "member_id": research}
            })),
        )
        .await;
        assert!(status.is_client_error());
        gateway.server.abort();
        let _ = gateway.server.await;
        drop(storage);

        let storage = Arc::new(SqliteStorage::open(&db).unwrap());
        let gateway = Gateway::start(
            root.path(),
            storage,
            vec![
                call(
                    "read",
                    "workflow_inspect",
                    json!({"view": "discussions", "post_id": answer}),
                ),
                text_round("Written"),
                text_round(SECOND),
            ],
        )
        .await;
        let working = gateway.stage(run, "stage.write", "stage.finish").await;
        assert!(matches!(
            asked_of_research(&working, second).delivery,
            BoardDeliveryState::Working { .. }
        ));
        {
            // The colleague was sent the short answer and read the rest.
            let requests = gateway.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            let input = serde_json::to_string(&requests[0].messages).unwrap();
            assert!(input.contains(FIRST) && !input.contains("Sources for First"));
            let read = serde_json::to_string(&requests[1].messages).unwrap();
            assert!(read.contains("Sources for First"));
        }
        gateway
            .request(
                &format!("/api/workflow-runs/{run}/events"),
                Some(json!({"kind": "stage.second", "payload": null})),
            )
            .await;
        let last = gateway.answer(run, second).await;
        let board = gateway.stage(run, "stage.finish", "completed").await;

        let replies: Vec<_> = board
            .posts
            .iter()
            .filter(|post| post.author_id == research)
            .map(|post| (post.id, post.post.body.as_str(), post.post.answers))
            .collect();
        assert_eq!(
            replies,
            [(answer, FIRST, Some(first)), (last, SECOND, Some(second))]
        );
        assert_eq!(gateway.requests.lock().unwrap().len(), 3);
        let detail = gateway
            .request(&format!("/api/workflow-runs/{run}"), None)
            .await;
        let calls = detail["journal"].as_array().unwrap().iter();
        assert_eq!(calls.filter(|e| e["kind"] == "agent_call").count(), 3);
        let credited = board.posts.iter().find(|post| post.id == answer).unwrap();
        assert_eq!(credited.source.agent_id.as_deref(), Some("editor"));
        // The workers have gone and the run is over. The findings stay.
        let saved = gateway
            .request(
                &format!("{}/posts/{answer}/findings", board_path(run)),
                None,
            )
            .await;
        assert_eq!(saved["body"], "# Sources for First");
        let (status, _) = live_http_json(
            gateway.address,
            Method::GET,
            &format!("{}/posts/{first}/findings", board_path(run)),
            None,
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::NOT_FOUND);
        gateway.server.abort();
    })
    .await;
}

/// Waits for the work its writer asked for before the writer's last turn.
/// With `args.cues`, the work and then that turn each wait for a cue, so a
/// test can stop the gateway during the wait and after it.
const LAST_ANSWER_SCRIPT: &str = r##"
    const cue = async kind => { if (args.cues) await awaitEvent({kinds: [kind]}); };
    const writer = await session({
        agent: "editor", label: "writer", tools: ["workflow_board_read", "workflow_board_post"]
    });
    await openBoard({
        workers: [
            {worker_id: writer.workerId, address: "writer", responsibility: "Prepare the copy"}
        ],
        specialists: [{
            address: "research",
            responsibility: "Looks into how others do it",
            run: async ({task}) => {
                await cue("stage.research");
                return {summary: await agent(task, {agent: "editor", maxAttempts: 1})};
            },
        }],
    });
    await send(writer, "Begin the page", {maxAttempts: 1});
    await specialistsFinished();
    await cue("stage.finish");
    await send(writer, "Finish the page", {maxAttempts: 1});
    await specialistsFinished();
    await close(writer);
    return "done";
"##;

/// The writer's first turn, which asks for work as the last thing it does.
fn asks_for_research() -> Vec<Vec<StreamChunk>> {
    vec![
        call(
            "ask",
            "workflow_control",
            json!({
                "action": "discussion_open", "title": "Parser", "send_id": "parser",
                "body": "Which one handles comments?",
                "request_work": [{"to": "research", "task": "Compare the parsers"}]
            }),
        ),
        text_round("Asked"),
    ]
}

impl Gateway {
    async fn start_last_answer(&self, topic: Uuid, cues: bool) -> Uuid {
        let started = self
            .request(
                &format!("/api/topics/{topic}/workflow-runs"),
                Some(json!({
                    "source": LAST_ANSWER_SCRIPT, "args": {"cues": cues}, "budget": null
                })),
            )
            .await;
        started["id"].as_str().unwrap().parse().unwrap()
    }
}

/// A worker asks for work with the last thing it does in its turn. The script
/// can still wait for that work, and give the worker a turn that carries what
/// came of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_waits_for_work_asked_for_as_a_turn_ends() {
    journey(async {
        const FOUND: &str = "Only the second parser handles comments.";
        let root = scratch_tempdir();
        let db = root.path().join("board-specialist-last.db");
        let storage = Arc::new(SqliteStorage::open(&db).unwrap());
        let topic = storage.general_scope().await.unwrap().id;
        register_agent(storage.as_ref(), "editor").await;
        let mut rounds = asks_for_research();
        rounds.extend([text_round(FOUND), text_round("Finished")]);
        let gateway = Gateway::start(root.path(), storage, rounds).await;
        let run = gateway.start_last_answer(topic, false).await;
        gateway.wait(run, "completed").await;
        let inputs = gateway.take_inputs(4);
        assert!(inputs[2].contains("Compare the parsers"));
        assert!(inputs[3].contains("Finish the page") && inputs[3].contains(FOUND));
        gateway.server.abort();
    })
    .await;
}

/// A script that was waiting for its specialists when the gateway stopped
/// waits on when the run resumes. One that had finished waiting goes past the
/// wait again, and no work is done twice.
#[tokio::test(flavor = "multi_thread")]
async fn a_wait_for_specialists_survives_a_restart() {
    journey(async {
        const FOUND: &str = "Only the second parser handles comments.";
        let root = scratch_tempdir();
        let db = root.path().join("board-specialist-resume.db");
        let storage = Arc::new(SqliteStorage::open(&db).unwrap());
        let topic = storage.general_scope().await.unwrap().id;
        register_agent(storage.as_ref(), "editor").await;
        let gateway = Gateway::start(root.path(), storage.clone(), asks_for_research()).await;
        let run = gateway.start_last_answer(topic, true).await;
        gateway.wait(run, "stage.research").await;
        let board = gateway.board(run).await;
        let research = member(&board, "research");
        let request = board.posts[0].id;
        let detail = gateway
            .request(&format!("/api/workflow-runs/{run}"), None)
            .await;
        assert!(
            detail["journal"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["result"]["run_id"] == json!(run)
                    && entry["result"]["requests"]
                        == json!([{"post_id":request, "member_id":research}])),
            "the journal identifies the request still waiting for a reply"
        );
        assert_eq!(gateway.requests.lock().unwrap().len(), 2);
        gateway.server.abort();
        let _ = gateway.server.await;
        drop(storage);

        // Stopped during the wait, with the work still to do.
        let storage = Arc::new(SqliteStorage::open(&db).unwrap());
        let gateway = Gateway::start(root.path(), storage.clone(), vec![text_round(FOUND)]).await;
        gateway.stage(run, "stage.research", "stage.finish").await;
        assert_eq!(gateway.requests.lock().unwrap().len(), 1);
        gateway.server.abort();
        let _ = gateway.server.await;
        drop(storage);

        // Stopped after it, with the reply posted.
        let storage = Arc::new(SqliteStorage::open(&db).unwrap());
        let gateway = Gateway::start(root.path(), storage, vec![text_round("Finished")]).await;
        let board = gateway.stage(run, "stage.finish", "completed").await;
        let inputs = gateway.take_inputs(1);
        assert!(inputs[0].contains("Finish the page") && inputs[0].contains(FOUND));
        let research = member(&board, "research");
        let replies = board.posts.iter().filter(|post| post.author_id == research);
        assert_eq!(replies.count(), 1);
        gateway.server.abort();
    })
    .await;
}

/// Stopping a run ends the work its specialists were asked for. Whoever asked
/// is told, and neither a late cue nor another request starts anything.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_run_starts_no_more_work_for_a_specialist() {
    journey(async {
        let root = scratch_tempdir();
        let db = root.path().join("board-specialist-stop.db");
        let storage = Arc::new(SqliteStorage::open(&db).unwrap());
        let topic = storage.general_scope().await.unwrap().id;
        register_agent(storage.as_ref(), "editor").await;
        let gateway = Gateway::start(root.path(), storage.clone(), vec![]).await;
        let (run, discussion) = gateway.research(topic).await;
        let request = gateway.ask_research(run, discussion, "Second").await;
        gateway.wait(run, "stage.second").await;
        gateway
            .request(&format!("/api/workflow-runs/{run}/cancel"), Some(json!({})))
            .await;
        gateway.server.abort();
        let _ = gateway.server.await;
        drop(storage);

        let storage = Arc::new(SqliteStorage::open(&db).unwrap());
        let gateway = Gateway::start(root.path(), storage, vec![]).await;
        let board = gateway.board(run).await;
        assert!(board.ended);
        assert!(matches!(
            asked_of_research(&board, request).delivery,
            BoardDeliveryState::Missed { .. }
        ));
        let mut again = reply(discussion, "And now?");
        again["addressed"] = json!([{
            "kind": "specialist", "member_id": member(&board, "research"), "task": "First"
        }]);
        for (path, body) in [
            (board_path(run), again),
            (
                format!("/api/workflow-runs/{run}/events"),
                json!({"kind": "stage.second", "payload": null}),
            ),
        ] {
            let (status, _) =
                live_http_json(gateway.address, Method::POST, &path, Some(body)).await;
            assert_eq!(status, reqwest::StatusCode::CONFLICT, "{path}");
        }
        assert_eq!(gateway.board(run).await.posts.len(), board.posts.len());
        assert!(gateway.requests.lock().unwrap().is_empty());
        gateway.server.abort();
    })
    .await;
}

/// A model that is asked and never answers, so its work stays under way.
struct NeverAnswers(Arc<Mutex<Vec<CompletionRequest>>>);

#[async_trait::async_trait]
impl LlmProvider for NeverAnswers {
    fn model_id(&self) -> &str {
        "board-writer"
    }

    async fn complete(&self, _: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        unreachable!("workflow calls stream")
    }

    async fn complete_with_tools(
        &self,
        _: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("workflow calls stream")
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        self.0.lock().unwrap().push(request);
        Box::pin(futures::stream::pending())
    }
}

/// A run that works with one agent at a time is asked for two pieces of work.
/// Only the one its agent is on shows as begun. Whether the run is stopped or
/// its script returns, both then end, each with its own reason, and the one
/// that waited never starts.
#[tokio::test(flavor = "multi_thread")]
async fn work_shows_as_begun_only_once_an_agent_is_on_it() {
    journey(async {
        let root = scratch_tempdir();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap().id;
        register_agent(storage.as_ref(), "editor").await;
        let requests = Arc::default();
        let gateway = Gateway::with_provider(
            root.path(),
            storage,
            Arc::new(NeverAnswers(Arc::clone(&requests))),
            requests,
            Default::default(),
        )
        .await;
        for stopped in [true, false] {
            let started = gateway
                .request(
                    &format!("/api/topics/{topic}/workflow-runs"),
                    Some(json!({
                        "source": RESEARCH_SCRIPT, "args": {},
                        "budget": {"max_concurrent_agent_calls": 1}
                    })),
                )
                .await;
            let run: Uuid = started["id"].as_str().unwrap().parse().unwrap();
            gateway.wait(run, "stage.write").await;
            let discussion = gateway.board(run).await.posts[0].id;
            let begun = gateway.ask_research(run, discussion, "First").await;
            gateway.wait_working(run, begun).await;
            while gateway.requests.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let queued = gateway.ask_research(run, discussion, "Third").await;
            // The script has taken both up once four board steps are done:
            // the board, its discussion and the two requests.
            loop {
                let detail = gateway
                    .request(&format!("/api/workflow-runs/{run}"), None)
                    .await;
                let steps = detail["journal"].as_array().unwrap().iter();
                if steps
                    .filter(|e| e["kind"] == "board" && e["status"] == "completed")
                    .count()
                    == 4
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let board = gateway.board(run).await;
            assert!(matches!(
                asked_of_research(&board, begun).delivery,
                BoardDeliveryState::Working { .. }
            ));
            assert!(matches!(
                asked_of_research(&board, queued).delivery,
                BoardDeliveryState::Waiting
            ));

            let (path, body) = if stopped {
                ("cancel", json!({}))
            } else {
                ("events", json!({"kind": "stage.return", "payload": null}))
            };
            gateway
                .request(&format!("/api/workflow-runs/{run}/{path}"), Some(body))
                .await;
            let ended = loop {
                let board = gateway.board(run).await;
                if board.ended {
                    break board;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            for (request, reason) in [(begun, "finished"), (queued, "started")] {
                let delivery = &asked_of_research(&ended, request).delivery;
                assert!(
                    matches!(delivery, BoardDeliveryState::Missed { reason: told }
                        if told.contains(reason)),
                    "{delivery:?}"
                );
            }
            assert_eq!(ended.posts.len(), board.posts.len());
            assert_eq!(
                std::mem::take(&mut *gateway.requests.lock().unwrap()).len(),
                1
            );
        }
        gateway.server.abort();
    })
    .await;
}

/// Resuming a calculation does not need a second host call. Simply
/// returning a pending promise still leaves the work waiting for a place.
#[tokio::test(flavor = "multi_thread")]
async fn a_specialist_can_compute_after_yielding_while_its_agent_is_queued() {
    journey(async {
        let root = scratch_tempdir();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap().id;
        register_agent(storage.as_ref(), "editor").await;
        let requests = Arc::default();
        let gateway = Gateway::with_provider(
            root.path(),
            storage,
            Arc::new(NeverAnswers(Arc::clone(&requests))),
            requests,
            Default::default(),
        ).await;
        let source = r#"
            await openBoard({workers: [], specialists: [{
                address: "research", responsibility: "Compute", run: async ({task}) => {
                    const call = agentStart(task, {agent:"editor"});
                    if (task === "Delegate") return call.result;
                    if (task === "Compare") await Promise.resolve().then(() => 42);
                    if (task === "Estimate") {
                        await Promise.resolve();
                        for (;;) {}
                    }
                    return {summary: await call.result};
                }
            }]});
            await openDiscussion({title: "Costs", body: "Best print run?"});
            await awaitEvent({kinds:["stage.finish"]});
        "#;
        let started = gateway.request(
            &format!("/api/topics/{topic}/workflow-runs"),
            Some(json!({"source": source, "args": {}, "budget": {"max_concurrent_agent_calls": 1}})),
        ).await;
        let run = started["id"].as_str().unwrap().parse().unwrap();
        gateway.wait(run, "stage.finish").await;
        let discussion = gateway.board(run).await.posts[0].id;
        let busy = gateway.ask_research(run, discussion, "Print").await;
        gateway.wait_working(run, busy).await;
        while gateway.requests.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let queued = gateway.ask_research(run, discussion, "Delegate").await;
        for task in ["Compare", "Estimate"] {
            let calculating = gateway.ask_research(run, discussion, task).await;
            gateway.wait_working(run, calculating).await;
        }
        assert!(matches!(
            asked_of_research(&gateway.board(run).await, queued).delivery,
            BoardDeliveryState::Waiting
        ));
        assert_eq!(gateway.requests.lock().unwrap().len(), 1);
        gateway.request(&format!("/api/workflow-runs/{run}/cancel"), Some(json!({}))).await;
        gateway.server.abort();
    })
    .await;
}

/// When the requested worker or child cannot start, the function
/// itself can still take over the work.
#[tokio::test(flavor = "multi_thread")]
async fn a_specialist_that_continues_after_a_refusal_is_working() {
    journey(async {
        let root = scratch_tempdir();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap().id;
        let gateway = Gateway::start(root.path(), storage, vec![]).await;
        let source = r#"
            await openBoard({workers: [], specialists: [{
                address: "research", responsibility: "Compute", run: async ({task}) => {
                    try {
                        if (task === "Estimate") await workflow("missing");
                        else await agent("Compare", {agent: "missing"});
                    } catch {
                        if (task === "Estimate") await wait({timerMs: 120000});
                        else for (;;) {}
                    }
                    return {summary:"Done"};
                }
            }]});
            await openDiscussion({title: "Costs", body: "Best print run?"});
            await awaitEvent({kinds:["stage.finish"]});
        "#;
        let started = gateway
            .request(
                &format!("/api/topics/{topic}/workflow-runs"),
                Some(json!({"source": source, "args": {}})),
            )
            .await;
        let run = started["id"].as_str().unwrap().parse().unwrap();
        gateway.wait(run, "stage.finish").await;
        let discussion = gateway.board(run).await.posts[0].id;
        for task in ["Estimate", "Compare"] {
            let asked = gateway.ask_research(run, discussion, task).await;
            gateway.wait_working(run, asked).await;
        }
        gateway
            .request(&format!("/api/workflow-runs/{run}/cancel"), Some(json!({})))
            .await;
        assert!(gateway.requests.lock().unwrap().is_empty());
        gateway.server.abort();
    })
    .await;
}

/// Someone watching a calculation that never returns can see it has
/// begun and stop the run before the engine has to end it at its limit.
#[tokio::test(flavor = "multi_thread")]
async fn a_specialist_computing_locally_is_working_before_its_function_returns() {
    journey(async {
        let root = scratch_tempdir();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap().id;
        let gateway = Gateway::start(root.path(), storage, vec![]).await;
        let source = r#"
            await openBoard({workers: [], specialists: [{
                address: "research", responsibility: "Compute", run: () => { for (;;) {} }
            }]});
            await openDiscussion({title: "Costs", body: "Best print run?"});
            await awaitEvent({kinds:["stage.finish"]});
        "#;
        let started = gateway
            .request(
                &format!("/api/topics/{topic}/workflow-runs"),
                Some(json!({
                    "source": source, "args": {}
                })),
            )
            .await;
        let run = started["id"].as_str().unwrap().parse().unwrap();
        gateway.wait(run, "stage.finish").await;
        let discussion = gateway.board(run).await.posts[0].id;
        let asked = gateway
            .ask_research(run, discussion, "Compare print runs")
            .await;
        gateway.wait_working(run, asked).await;
        gateway
            .request(&format!("/api/workflow-runs/{run}/cancel"), Some(json!({})))
            .await;
        assert!(gateway.requests.lock().unwrap().is_empty());
        gateway.server.abort();
    })
    .await;
}

/// A request received during closing and one whose first call crosses
/// into closing must both leave the report's one call available.
#[tokio::test(flavor = "multi_thread")]
async fn a_specialist_cannot_spend_the_scripts_closing_reserve() {
    for already_closing in [true, false] {
        journey(check_closing_reserve(already_closing)).await;
    }
}

async fn check_closing_reserve(already_closing: bool) {
    let root = scratch_tempdir();
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap().id;
    register_agent(storage.as_ref(), "editor").await;
    let gateway = Gateway::start(root.path(), storage, vec![text_round("Report")]).await;
    let source = r#"
        const closeBudget = async () => {
            const budget = await budgetSnapshot();
            if (!budget.winding_down) throw new Error("Expected closing budget");
        };
        await openBoard({ workers: [], specialists: [{
            address: "research", responsibility: "Research",
            run: async ({task}) => {
                if (args.alreadyClosing) throw new Error("New work began during closing");
                await closeBudget();
                return {summary: await agent(task, {agent:"editor"})};
            }
        }] });
        await openDiscussion({title:"Copy", body:"What did we find?"});
        if (args.alreadyClosing) await closeBudget();
        await awaitEvent({kinds:["stage.finish"]});
        await specialistsFinished();
        return await agent("Write the closing report", {agent:"editor"});
    "#;
    let started = gateway.request(&format!("/api/topics/{topic}/workflow-runs"), Some(json!({
        "source": source, "args": {"alreadyClosing": already_closing},
        "budget": {"max_total_tokens": 10, "reserved_closing_tokens": 10, "max_agent_calls": 1}
    }))).await;
    let run = started["id"].as_str().unwrap().parse().unwrap();
    gateway.wait(run, "stage.finish").await;
    let discussion = gateway.board(run).await.posts[0].id;
    let asked = gateway
        .ask_research(run, discussion, "Find other implementations")
        .await;
    let board = gateway.stage(run, "stage.finish", "completed").await;
    let delivery = &asked_of_research(&board, asked).delivery;
    assert!(
        matches!(delivery, BoardDeliveryState::Missed { reason } if reason.contains("allowance")),
        "{delivery:?}"
    );
    assert!(
        board
            .posts
            .iter()
            .any(|post| post.post.reply_to == Some(asked) && post.post.answers.is_none())
    );
    let calls = gateway.requests.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(
        serde_json::to_string(&calls[0].messages)
            .unwrap()
            .contains("Write the closing report")
    );
    gateway.server.abort();
}
