#![allow(clippy::unwrap_used)]

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::{collections::VecDeque, sync::Mutex};

use async_trait::async_trait;
use axum::{Json, Router, routing::post};
use reqwest::StatusCode;
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use swage_core::{
    CompletionRequest, CompletionResponse, ProviderError, StreamChunk, ToolCompletionRequest,
    ToolCompletionResponse,
};
use swage_gateway::channel_gateway::ExternalChannelIntegration;
use swage_gateway::{server::build_router, state::AppState};
use swage_provider::LlmProvider;
use swage_storage::{
    NewChannelInboundMessage, NewChannelLink, SqliteStorage,
    store::{
        ChannelLinkStore, ChannelQueueStore, DeliveryStore, SessionStore, ThreadStore, TopicStore,
        TurnQueueStore,
    },
};

use crate::support::start_live_server;

struct MockProvider {
    rounds: Mutex<VecDeque<Vec<StreamChunk>>>,
}

impl MockProvider {
    fn new(rounds: Vec<Vec<StreamChunk>>) -> Self {
        Self {
            rounds: Mutex::new(rounds.into()),
        }
    }
}

#[async_trait]
impl LlmProvider for MockProvider {
    fn model_id(&self) -> &str {
        "external-channel-mock"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        unreachable!("integration tests use streaming only")
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("integration tests use streaming only")
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let chunks = self.rounds.lock().unwrap().pop_front().unwrap_or_else(|| {
            vec![StreamChunk::Done {
                finish_reason: None,
            }]
        });
        Box::pin(futures::stream::iter(chunks))
    }
}

async fn start_test_server(provider: impl LlmProvider + 'static) -> SocketAddr {
    start_channel_server(provider, None).await.0
}

async fn start_channel_server(
    provider: impl LlmProvider + 'static,
    telegram: Option<swage_gateway::telegram::TelegramClient>,
) -> (SocketAddr, Arc<SqliteStorage>) {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let mut state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider),
        swage_config::ResolvedConfig::default(),
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    state.telegram = telegram.map(Arc::new);
    let router: Router = build_router(state);

    (start_live_server(router).await.0, storage)
}

#[tokio::test(flavor = "multi_thread")]
async fn queued_channel_drain_carries_the_created_turn_id_into_the_delivery_record() {
    let directory = tempfile::tempdir().expect("queue database directory");
    let database_path = directory.path().join("queue.db");
    let storage = Arc::new(SqliteStorage::open(&database_path).expect("queue storage"));
    let topic = storage.general_scope().await.expect("default topic");
    storage
        .upsert_channel_link(NewChannelLink {
            integration: "dev_dm".into(),
            account: "queue-account".into(),
            conversation: "queue-user".into(),
            topic_id: topic.id,
            agent_id: "gateway".into(),
            session_id: None,
            home_target: None,
        })
        .await
        .expect("channel link");
    storage
        .ingest_channel_inbound(
            vec![NewChannelInboundMessage {
                integration: "dev_dm".into(),
                account: "queue-account".into(),
                conversation: "queue-user".into(),
                external_id: "queued-1".into(),
                sender: "queue-user".into(),
                content: "drain this queued message".into(),
                ..Default::default()
            }],
            "dev_dm",
            "queue-account",
            "queued-1",
        )
        .await
        .expect("queue inbound message");

    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(MockProvider::new(vec![vec![
            StreamChunk::Delta {
                content: "queued reply".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]])),
        swage_config::ResolvedConfig::default(),
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    swage_gateway::channel_gateway::drain_channel_queue_checked(&state)
        .await
        .expect("drain queued channel origin");

    let session = storage
        .find_session_by_channel_origin("dev_dm", "queue-account", "queue-user")
        .await
        .expect("look up channel session")
        .expect("drain creates the linked session");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if !storage
                .list_delivery_records_by_session(session.id)
                .await
                .unwrap()
                .is_empty()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the queued turn must finish and record its delivery");
    let turn = storage
        .list_by_session(session.id)
        .await
        .expect("list channel threads")
        .into_iter()
        .next()
        .expect("channel thread");
    let turn = swage_storage::store::TurnStore::list_turns_by_thread(&*storage, turn.id)
        .await
        .expect("list channel turns")
        .into_iter()
        .next()
        .expect("drain creates one turn");
    let deliveries = storage
        .list_delivery_records_by_session(session.id)
        .await
        .expect("read durable delivery record");
    let inbound_turn_id: Option<String> = Connection::open(&database_path)
        .expect("open queue database for durable provenance check")
        .query_row(
            "SELECT turn_id
             FROM channel_inbound_messages
             WHERE integration = ?1
               AND account = ?2
               AND conversation = ?3
               AND external_id = ?4",
            ["dev_dm", "queue-account", "queue-user", "queued-1"],
            |row| row.get(0),
        )
        .expect("the inbound row remains available for provenance audit");

    assert_eq!(deliveries.len(), 1);
    assert_eq!(inbound_turn_id, Some(turn.id.to_string()));
    assert_eq!(deliveries[0].turn_id, Some(turn.id));
    assert!(
        storage
            .list_pending_channel_origins()
            .await
            .expect("inspect queue after drain")
            .is_empty(),
        "the queued row must have been claimed by the turn before delivery"
    );
}

async fn start_file_backed_test_server(
    db_path: &std::path::Path,
    provider: impl LlmProvider + 'static,
) -> SocketAddr {
    let storage = Arc::new(SqliteStorage::open(db_path).unwrap());
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider),
        swage_config::ResolvedConfig::default(),
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let router: Router = build_router(state);
    start_live_server(router).await.0
}

async fn start_webhook_server() -> (String, mpsc::UnboundedReceiver<Value>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let app = Router::new().route(
        "/",
        post(move |Json(body): Json<Value>| {
            let tx = tx.clone();
            async move {
                tx.send(body).unwrap();
                StatusCode::OK
            }
        }),
    );

    let (addr, _server) = start_live_server(app).await;
    (format!("http://{addr}/"), rx)
}

async fn post_json(addr: SocketAddr, path: &str, body: Value) -> (StatusCode, Value) {
    let response = reqwest::Client::new()
        .post(format!("http://{addr}{path}"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.json::<Value>().await.unwrap();
    (status, body)
}

async fn get_json(addr: SocketAddr, path: &str) -> (StatusCode, Value) {
    let response = reqwest::Client::new()
        .get(format!("http://{addr}{path}"))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.json::<Value>().await.unwrap();
    (status, body)
}

fn channel_target(integration: &str, account: &str, conversation: &str) -> Value {
    json!({
        "kind": "channel",
        "integration": integration,
        "account": account,
        "conversation": conversation,
    })
}

fn telegram_service() -> Router {
    Router::new().route(
        "/bottest/getMe",
        post(|| async { Json(json!({"ok": true, "result": {"id": 12345}})) }),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_later_telegram_refusal_does_not_erase_the_parts_already_received() {
    use swage_gateway::telegram::{TelegramClient, TelegramClientConfig};
    use swage_storage::{MessageStore, TurnStore};
    for (parts, status) in [
        (1, StatusCode::TOO_MANY_REQUESTS),
        (2, StatusCode::FORBIDDEN),
        (1, StatusCode::GATEWAY_TIMEOUT),
        (1, StatusCode::BAD_GATEWAY),
        (0, StatusCode::TOO_MANY_REQUESTS),
        (1, StatusCode::OK),
    ] {
        let (tx, mut requests) = mpsc::unbounded_channel();
        let next_id = Arc::new(std::sync::atomic::AtomicI64::new(1));
        let service = telegram_service().route(
            "/bottest/sendMessage",
            post(move |Json(body): Json<Value>| {
                let next_id = Arc::clone(&next_id);
                let tx = tx.clone();
                async move {
                    let text = body["text"].as_str().unwrap();
                    tx.send(text.len()).unwrap();
                    let code = if text == "!" { status } else { StatusCode::OK };
                    if code == StatusCode::OK {
                        let id = next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        (
                            code,
                            Json(json!({"ok": true, "result": {"message_id": id}})),
                        )
                    } else {
                        (code, Json(json!({"ok": false, "description": "refused"})))
                    }
                }
            }),
        );
        let (service, _server) = start_live_server(service).await;
        let client = TelegramClient::new(TelegramClientConfig {
            base_url: format!("http://{service}"),
            token: "test".into(),
            request_timeout: std::time::Duration::from_secs(5),
        })
        .unwrap();
        let (addr, storage) = start_channel_server(
            MockProvider::new(vec![vec![
                StreamChunk::Delta {
                    content: format!("{}!", "a".repeat(4096 * parts)),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ]]),
            Some(client),
        )
        .await;
        let telegram = channel_target("telegram", "bot", "777");
        let (http, body) = post_json(
            addr,
            "/api/channels/dev-dm/inbound",
            json!({
                "account":"work","user_id":"alice","text":"hello",
                "routing":{"deliver_to_origin":false,"explicit_targets":[telegram]}
            }),
        )
        .await;
        for _ in 0..parts {
            assert_eq!(requests.try_recv().unwrap(), 4096);
        }
        assert_eq!(requests.try_recv().unwrap(), 1);
        assert!(requests.try_recv().is_err());
        let records = storage.list_delivery_records().await.unwrap();
        assert_eq!(records.len(), 1);
        let record = &records[0];
        if parts == 0 {
            assert_eq!(record.status, "failed");
            assert_eq!(http, StatusCode::BAD_GATEWAY);
        } else if status == StatusCode::OK {
            assert_eq!(record.status, "sent");
            assert_eq!(body["delivered_to"], json!([telegram]));
        } else {
            assert_eq!(record.status, "uncertain");
            assert_eq!(http, StatusCode::ACCEPTED);
            assert_eq!(body["uncertain_to"], json!([telegram]));
            assert_eq!(body["delivered_to"], json!([]));
            let turn = storage
                .get_turn(record.turn_id.unwrap())
                .await
                .unwrap()
                .unwrap();
            let messages = storage
                .list_messages_by_thread(turn.thread_id)
                .await
                .unwrap();
            let notice = &messages
                .iter()
                .find(|m| {
                    m.origin == swage_storage::MessageOrigin::Platform && m.content.contains("777")
                })
                .unwrap()
                .content;
            assert!(
                notice.contains(if parts == 1 {
                    "first part"
                } else {
                    "first 2 parts"
                }),
                "{notice}"
            );
            assert!(
                notice.contains(
                    if matches!(
                        status,
                        StatusCode::GATEWAY_TIMEOUT | StatusCode::BAD_GATEWAY
                    ) {
                        "may also have arrived"
                    } else {
                        "not delivered"
                    }
                ),
                "{notice}"
            );
            assert!(
                record
                    .error
                    .as_ref()
                    .unwrap()
                    .contains(&format!("part {parts}"))
            );
            let (_, channels) = get_json(addr, "/api/channels").await;
            let channel = channels["channels"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["integration"] == "telegram")
                .unwrap();
            assert_eq!(channel["uncertain_replies"]["conversation"], "777");
            assert_eq!(channel["delivery_count"], 0);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn inbound_responses_distinguish_unconfirmed_replies_from_failures() {
    check_inbound_delivery(StatusCode::GATEWAY_TIMEOUT, "uncertain").await;
    check_inbound_delivery(StatusCode::BAD_GATEWAY, "uncertain").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn inbound_responses_keep_confirmed_deliveries_alongside_refusals() {
    check_inbound_delivery(
        (
            StatusCode::OK,
            Json(json!({"ok": true, "result": {"message_id": 1}})),
        ),
        "sent",
    )
    .await;
    check_inbound_delivery(StatusCode::FORBIDDEN, "failed").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_receipt_page_cannot_refuse_a_reply_already_taken() {
    use axum::{response::Redirect, routing::get};
    let pages = Router::new()
        .route("/refused", get(|| async { StatusCode::FORBIDDEN }))
        .route("/loop", get(|| async { Redirect::to("/loop") }))
        .route(
            "/received",
            get(|| async {
                (
                    StatusCode::OK,
                    Json(json!({"ok": true, "result": {"message_id": 1}})),
                )
            }),
        );
    let (pages, _server) = start_live_server(pages).await;
    for (page, expected) in [
        (format!("http://{pages}/refused"), "uncertain"),
        ("http://127.0.0.1:0/missing".to_owned(), "uncertain"),
        (format!("http://{pages}/loop"), "uncertain"),
        (format!("http://{pages}/received"), "sent"),
    ] {
        check_inbound_delivery(Redirect::to(&page), expected).await;
    }
}

async fn check_inbound_delivery(
    answer: impl axum::response::IntoResponse + Clone + Send + Sync + 'static,
    expected: &str,
) {
    use swage_gateway::telegram::{TelegramClient, TelegramClientConfig};
    let (tx, mut received) = mpsc::unbounded_channel();
    let destination = post(move |Json(body): Json<Value>| {
        tx.send(body).unwrap();
        std::future::ready(answer.clone())
    });
    let service = telegram_service()
        .route("/bottest/sendMessage", destination.clone())
        .route("/hook", destination)
        .route("/refuse", post(|| async { StatusCode::FORBIDDEN }));
    let (service, _server) = start_live_server(service).await;
    let telegram = channel_target("telegram", "bot", "777");
    let webhook = json!({"kind":"webhook","url":format!("http://{service}/hook")});
    let refused = json!({"kind":"webhook","url":format!("http://{service}/refuse")});
    for (path, origin) in [
        ("dev-dm", channel_target("dev_dm", "work", "alice")),
        (
            "dev-thread",
            channel_target("dev_thread", "work", "room/topic"),
        ),
    ] {
        for target in [&telegram, &webhook] {
            for (mixed, reverse) in [(false, false), (true, false), (true, true)] {
                let client = TelegramClient::new(TelegramClientConfig {
                    base_url: format!("http://{service}"),
                    token: "test".into(),
                    request_timeout: std::time::Duration::from_secs(5),
                })
                .unwrap();
                let (addr, storage) = start_channel_server(
                    MockProvider::new(vec![vec![
                        StreamChunk::Delta {
                            content: "once".into(),
                        },
                        StreamChunk::Done {
                            finish_reason: None,
                        },
                    ]]),
                    Some(client),
                )
                .await;
                let mut request = if path == "dev-dm" {
                    json!({"account":"work","user_id":"alice","text":"hello"})
                } else {
                    json!({"account":"work","channel_id":"room","thread_id":"topic","text":"hello"})
                };
                request["routing"] = if !mixed {
                    json!({"deliver_to_origin":false,"explicit_targets":[target]})
                } else if reverse {
                    json!({"home_target":refused,"explicit_targets":[target]})
                } else {
                    json!({"home_target":target,"explicit_targets":[refused]})
                };
                if mixed && expected == "uncertain" {
                    request["routing"]["store_local_output"] = json!(true);
                }
                let (status, body) =
                    post_json(addr, &format!("/api/channels/{path}/inbound"), request).await;
                let sent = received.try_recv().unwrap();
                assert!(sent["text"] == "once" || sent["content"] == "once");
                assert!(received.try_recv().is_err());
                if expected == "failed" {
                    // A development origin takes no messages. It alone
                    // cannot turn outright refusals into a partial send.
                    assert_eq!(status, StatusCode::BAD_GATEWAY);
                    assert_eq!(body["code"], "delivery_failed");
                    continue;
                }
                assert_eq!(status, StatusCode::ACCEPTED, "{body}");
                let mut delivered = Vec::new();
                if mixed {
                    delivered.push(origin.clone());
                }
                if expected == "sent" {
                    delivered.push(target.clone());
                    assert!(body.get("uncertain_to").is_none());
                } else {
                    if mixed {
                        delivered.push(json!({"kind":"local_storage"}));
                    }
                    assert_eq!(body["uncertain_to"], json!([target]));
                    use swage_storage::{MessageStore, TurnStore};
                    let records = storage.list_delivery_records().await.unwrap();
                    let record = records.iter().find(|r| r.target == *target).unwrap();
                    let turn = storage
                        .get_turn(record.turn_id.unwrap())
                        .await
                        .unwrap()
                        .unwrap();
                    let messages = storage
                        .list_messages_by_thread(turn.thread_id)
                        .await
                        .unwrap();
                    assert!(
                        messages
                            .iter()
                            .any(|m| m.origin == swage_storage::MessageOrigin::Platform
                                && m.content.contains("may have arrived"))
                    );
                    if target == &telegram {
                        let (_, channels) = get_json(addr, "/api/channels").await;
                        assert!(
                            channels["channels"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .any(|c| c["uncertain_replies"]["conversation"] == "777")
                        );
                    }
                }
                assert_eq!(body["delivered_to"], json!(delivered));
                if mixed {
                    assert_eq!(body["failed_to"], json!([refused]));
                }
                let (_, log) = get_json(
                    addr,
                    &format!(
                        "/api/deliveries/log?session_id={}",
                        body["session_id"].as_str().unwrap()
                    ),
                )
                .await;
                let entries = log["deliveries"].as_array().unwrap();
                assert_eq!(
                    entries.len(),
                    delivered.len() + usize::from(mixed) + usize::from(expected != "sent")
                );
                assert!(
                    entries
                        .iter()
                        .any(|entry| entry["target"] == *target && entry["status"] == expected)
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_dm_origin_reuses_session_and_delivers_to_origin_by_default() {
    let addr = start_test_server(MockProvider::new(vec![
        vec![
            StreamChunk::Delta {
                content: "first reply".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "second reply".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]))
    .await;

    let (status_a, body_a) = post_json(
        addr,
        "/api/channels/dev-dm/inbound",
        json!({
            "account": "workspace-a",
            "user_id": "alice",
            "text": "hello"
        }),
    )
    .await;
    assert_eq!(status_a, StatusCode::ACCEPTED);

    let (status_b, body_b) = post_json(
        addr,
        "/api/channels/dev-dm/inbound",
        json!({
            "account": "workspace-a",
            "user_id": "alice",
            "text": "hello again"
        }),
    )
    .await;
    assert_eq!(status_b, StatusCode::ACCEPTED);
    assert_eq!(body_a["session_id"], body_b["session_id"]);
    assert_eq!(
        body_b["delivered_to"].as_array().unwrap(),
        &vec![channel_target("dev_dm", "workspace-a", "alice")]
    );

    let (_, log) = get_json(
        addr,
        &format!(
            "/api/deliveries/log?session_id={}",
            body_b["session_id"].as_str().unwrap()
        ),
    )
    .await;
    let deliveries = log["deliveries"].as_array().unwrap();
    assert_eq!(deliveries.len(), 2);
    assert_eq!(deliveries[0]["content"], "first reply");
    assert_eq!(
        deliveries[0]["target"],
        channel_target("dev_dm", "workspace-a", "alice")
    );
    assert_eq!(deliveries[1]["content"], "second reply");
    assert_eq!(
        deliveries[1]["target"],
        channel_target("dev_dm", "workspace-a", "alice")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn external_channel_origin_reuses_session_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("channels.db");

    let first_addr = start_file_backed_test_server(
        &db_path,
        MockProvider::new(vec![vec![
            StreamChunk::Delta {
                content: "before restart".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]]),
    )
    .await;

    let (first_status, first_body) = post_json(
        first_addr,
        "/api/channels/dev-dm/inbound",
        json!({
            "account": "workspace-a",
            "user_id": "alice",
            "text": "hello"
        }),
    )
    .await;
    assert_eq!(first_status, StatusCode::ACCEPTED);

    let second_addr = start_file_backed_test_server(
        &db_path,
        MockProvider::new(vec![vec![
            StreamChunk::Delta {
                content: "after restart".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]]),
    )
    .await;

    let (second_status, second_body) = post_json(
        second_addr,
        "/api/channels/dev-dm/inbound",
        json!({
            "account": "workspace-a",
            "user_id": "alice",
            "text": "again"
        }),
    )
    .await;
    assert_eq!(second_status, StatusCode::ACCEPTED);
    assert_eq!(first_body["session_id"], second_body["session_id"]);

    let (_, log) = get_json(
        second_addr,
        &format!(
            "/api/deliveries/log?session_id={}",
            second_body["session_id"].as_str().unwrap()
        ),
    )
    .await;
    let deliveries = log["deliveries"].as_array().unwrap();
    assert_eq!(deliveries.len(), 2);
    assert_eq!(deliveries[0]["content"], "before restart");
    assert_eq!(deliveries[1]["content"], "after restart");
}

#[tokio::test(flavor = "multi_thread")]
async fn routing_keeps_direct_messages_and_threads_isolated() {
    let addr = start_test_server(MockProvider::new(vec![
        vec![
            StreamChunk::Delta {
                content: "alice".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "bob".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "thread one".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "thread two".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]))
    .await;

    let (_, alice) = post_json(
        addr,
        "/api/channels/dev-dm/inbound",
        json!({"account":"workspace-a","user_id":"alice","text":"a"}),
    )
    .await;
    let (_, bob) = post_json(
        addr,
        "/api/channels/dev-dm/inbound",
        json!({"account":"workspace-a","user_id":"bob","text":"b"}),
    )
    .await;
    let (_, thread_one) = post_json(
        addr,
        "/api/channels/dev-thread/inbound",
        json!({"account":"workspace-a","channel_id":"room-1","thread_id":"topic-1","text":"t1"}),
    )
    .await;
    let (_, thread_two) = post_json(
        addr,
        "/api/channels/dev-thread/inbound",
        json!({"account":"workspace-a","channel_id":"room-1","thread_id":"topic-2","text":"t2"}),
    )
    .await;

    assert_ne!(alice["session_id"], bob["session_id"]);
    assert_ne!(thread_one["session_id"], thread_two["session_id"]);
    assert_ne!(alice["session_id"], thread_one["session_id"]);

    let (_, alice_log) = get_json(
        addr,
        &format!(
            "/api/deliveries/log?session_id={}",
            alice["session_id"].as_str().unwrap()
        ),
    )
    .await;
    let (_, bob_log) = get_json(
        addr,
        &format!(
            "/api/deliveries/log?session_id={}",
            bob["session_id"].as_str().unwrap()
        ),
    )
    .await;
    let (_, thread_one_log) = get_json(
        addr,
        &format!(
            "/api/deliveries/log?session_id={}",
            thread_one["session_id"].as_str().unwrap()
        ),
    )
    .await;
    let (_, thread_two_log) = get_json(
        addr,
        &format!(
            "/api/deliveries/log?session_id={}",
            thread_two["session_id"].as_str().unwrap()
        ),
    )
    .await;

    assert_eq!(alice_log["deliveries"][0]["content"], "alice");
    assert_eq!(
        alice_log["deliveries"][0]["target"],
        channel_target("dev_dm", "workspace-a", "alice")
    );
    assert_eq!(bob_log["deliveries"][0]["content"], "bob");
    assert_eq!(
        bob_log["deliveries"][0]["target"],
        channel_target("dev_dm", "workspace-a", "bob")
    );
    assert_eq!(thread_one_log["deliveries"][0]["content"], "thread one");
    assert_eq!(
        thread_one_log["deliveries"][0]["target"],
        channel_target("dev_thread", "workspace-a", "room-1/topic-1")
    );
    assert_eq!(thread_two_log["deliveries"][0]["content"], "thread two");
    assert_eq!(
        thread_two_log["deliveries"][0]["target"],
        channel_target("dev_thread", "workspace-a", "room-1/topic-2")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn configured_home_target_and_local_storage_are_delivered_through_one_router() {
    let addr = start_test_server(MockProvider::new(vec![vec![
        StreamChunk::Delta {
            content: "routed".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]]))
    .await;

    let (status, body) = post_json(
        addr,
        "/api/channels/dev-dm/inbound",
        json!({
            "account": "workspace-a",
            "user_id": "alice",
            "text": "route this",
            "routing": {
                "home_target": {
                    "kind": "channel",
                    "integration": "dev_thread",
                    "account": "workspace-b",
                    "conversation": "room-9/topic-3"
                },
                "store_local_output": true
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        body["delivered_to"].as_array().unwrap(),
        &vec![
            channel_target("dev_dm", "workspace-a", "alice"),
            channel_target("dev_thread", "workspace-b", "room-9/topic-3"),
            json!({"kind": "local_storage"}),
        ]
    );

    let (_, log) = get_json(
        addr,
        &format!(
            "/api/deliveries/log?session_id={}",
            body["session_id"].as_str().unwrap()
        ),
    )
    .await;
    let deliveries = log["deliveries"].as_array().unwrap();
    assert_eq!(deliveries.len(), 3);
    assert_eq!(
        deliveries[0]["target"],
        channel_target("dev_dm", "workspace-a", "alice")
    );
    assert_eq!(
        deliveries[1]["target"],
        channel_target("dev_thread", "workspace-b", "room-9/topic-3")
    );
    assert_eq!(deliveries[2]["target"], json!({"kind": "local_storage"}));
    assert!(
        deliveries
            .iter()
            .all(|delivery| delivery["content"] == "routed")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_webhook_delivery_can_skip_origin() {
    let addr = start_test_server(MockProvider::new(vec![vec![
        StreamChunk::Delta {
            content: "rerouted".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]]))
    .await;
    let (webhook_url, mut webhook_events) = start_webhook_server().await;

    let (status, body) = post_json(
        addr,
        "/api/channels/dev-dm/inbound",
        json!({
            "account": "workspace-a",
            "user_id": "alice",
            "text": "webhook only",
            "routing": {
                "deliver_to_origin": false,
                "explicit_targets": [
                    {
                        "kind": "webhook",
                        "url": webhook_url
                    }
                ]
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        body["delivered_to"].as_array().unwrap(),
        &vec![json!({"kind": "webhook", "url": webhook_url})]
    );

    let webhook_payload = webhook_events.recv().await.expect("webhook payload");
    assert_eq!(webhook_payload["session_id"], body["session_id"]);
    assert_eq!(webhook_payload["content"], "rerouted");

    let (_, log) = get_json(
        addr,
        &format!(
            "/api/deliveries/log?session_id={}",
            body["session_id"].as_str().unwrap()
        ),
    )
    .await;
    assert_eq!(log["deliveries"].as_array().unwrap().len(), 1);
    assert_eq!(
        log["deliveries"][0]["target"],
        json!({"kind": "webhook", "url": webhook_url})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_origin_and_explicit_rules_do_not_duplicate_delivery() {
    let addr = start_test_server(MockProvider::new(vec![vec![
        StreamChunk::Delta {
            content: "once".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]]))
    .await;

    let (status, body) = post_json(
        addr,
        "/api/channels/dev-dm/inbound",
        json!({
            "account": "workspace-a",
            "user_id": "alice",
            "text": "dedupe",
            "routing": {
                "home_target": {
                    "kind": "channel",
                    "integration": "dev_dm",
                    "account": "workspace-a",
                    "conversation": "alice"
                },
                "explicit_targets": [
                    {
                        "kind": "channel",
                        "integration": "dev_dm",
                        "account": "workspace-a",
                        "conversation": "alice"
                    }
                ]
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        body["delivered_to"].as_array().unwrap(),
        &vec![channel_target("dev_dm", "workspace-a", "alice")]
    );

    let (_, log) = get_json(
        addr,
        &format!(
            "/api/deliveries/log?session_id={}",
            body["session_id"].as_str().unwrap()
        ),
    )
    .await;
    assert_eq!(log["deliveries"].as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_webhook_target_is_rejected() {
    let addr = start_test_server(MockProvider::new(vec![vec![
        StreamChunk::Delta {
            content: "ignored".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]]))
    .await;

    let (status, body) = post_json(
        addr,
        "/api/channels/dev-dm/inbound",
        json!({
            "account": "workspace-a",
            "user_id": "alice",
            "text": "bad url",
            "routing": {
                "deliver_to_origin": false,
                "explicit_targets": [
                    {
                        "kind": "webhook",
                        "url": "not a url"
                    }
                ]
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("is not a web address")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unavailable_webhook_target_fails_explicitly() {
    let addr = start_test_server(MockProvider::new(vec![vec![
        StreamChunk::Delta {
            content: "ignored".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]]))
    .await;

    let (status, body) = post_json(
        addr,
        "/api/channels/dev-dm/inbound",
        json!({
            "account": "workspace-a",
            "user_id": "alice",
            "text": "down webhook",
            "routing": {
                "deliver_to_origin": false,
                "explicit_targets": [
                    {
                        "kind": "webhook",
                        "url": "http://127.0.0.1:1/"
                    }
                ]
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(body["code"], "delivery_failed");
    assert!(
        !body["message"]
            .as_str()
            .unwrap()
            .contains("validation error")
    );
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("the web address")
    );
}

#[test]
fn external_channel_integrations_serialise_as_documented_names() {
    assert_eq!(
        serde_json::to_value(ExternalChannelIntegration::DevDm).unwrap(),
        Value::String("dev_dm".into())
    );
    assert_eq!(
        serde_json::to_value(ExternalChannelIntegration::DevThread).unwrap(),
        Value::String("dev_thread".into())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn busy_channel_messages_join_the_shared_queue_and_deliver_its_single_reply() {
    let directory = tempfile::tempdir().unwrap();
    let database_path = directory.path().join("busy-channel.db");
    let storage = Arc::new(SqliteStorage::open(&database_path).unwrap());
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(MockProvider::new(vec![vec![
            StreamChunk::Delta {
                content: "all inputs answered".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]])),
        swage_config::ResolvedConfig::default(),
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let conversation =
        swage_gateway::service::ConversationService::new(storage.clone(), storage.clone())
            .create_conversation()
            .await
            .unwrap();
    let session_id = conversation.id;
    let topic = storage.general_scope().await.unwrap();
    storage
        .upsert_channel_link(NewChannelLink {
            integration: "dev_dm".into(),
            account: "queue-account".into(),
            conversation: "queue-user".into(),
            topic_id: topic.id,
            agent_id: "gateway".into(),
            session_id: Some(session_id),
            home_target: None,
        })
        .await
        .unwrap();
    let active = swage_gateway::automated_turn::create_placeholder_turn(
        &state, session_id, "gateway", "busy",
    )
    .await
    .unwrap();
    state
        .occupy_session(session_id, tokio_util::sync::CancellationToken::new())
        .await;
    storage
        .ingest_channel_inbound(
            vec!["first", "second"]
                .into_iter()
                .enumerate()
                .map(|(index, content)| NewChannelInboundMessage {
                    integration: "dev_dm".into(),
                    account: "queue-account".into(),
                    conversation: "queue-user".into(),
                    external_id: index.to_string(),
                    sender: "queue-user".into(),
                    content: content.into(),
                    ..Default::default()
                })
                .collect(),
            "dev_dm",
            "queue-account",
            "2",
        )
        .await
        .unwrap();
    swage_gateway::channel_gateway::drain_channel_queue_checked(&state)
        .await
        .unwrap();
    let queued = state
        .storage
        .list_queued_turn_inputs(session_id)
        .await
        .unwrap();
    assert_eq!(
        queued
            .iter()
            .map(|item| item.content.as_str())
            .collect::<Vec<_>>(),
        vec!["first", "second"],
        "busy channel inputs must enter the session queue"
    );
    swage_gateway::channel_gateway::drain_channel_queue_checked(&state)
        .await
        .unwrap();
    assert_eq!(
        state
            .storage
            .list_queued_turn_inputs(session_id)
            .await
            .unwrap()
            .len(),
        2,
        "a second inbox poll must not enqueue the same inputs again"
    );
    assert!(
        storage
            .list_pending_channel_origins()
            .await
            .unwrap()
            .is_empty()
    );
    let connection = Connection::open(&database_path).unwrap();
    let presented: i64 = connection
        .query_row(
            "SELECT count(*) FROM channel_inbound_messages WHERE state = 'presented'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        presented, 0,
        "inbox rows are presented by the drain, not the enqueue"
    );
    let thread = storage.list_by_session(session_id).await.unwrap()[0].id;
    swage_gateway::turn_queue::queue_input(
        &state,
        session_id,
        thread,
        swage_gateway::turn::TurnInput::text("third, from HTTP"),
        None,
    )
    .await
    .unwrap();
    let reopened = SqliteStorage::open(&database_path).unwrap();
    let persisted = reopened.list_queued_turn_inputs(session_id).await.unwrap();
    assert_eq!(
        persisted.len(),
        3,
        "a new connection sees durable waiting inputs"
    );
    assert_eq!(persisted[0].id, queued[0].id);
    assert_eq!(persisted[1].id, queued[1].id);
    state.vacate_session(session_id).await;
    assert!(
        swage_gateway::turn_queue::drain_queue(&state, session_id)
            .await
            .unwrap()
            .is_none()
    );
    let presented: i64 = connection
        .query_row(
            "SELECT count(*) FROM channel_inbound_messages WHERE state = 'presented'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        presented, 0,
        "a failed turn claim leaves inbox ownership waiting"
    );
    assert_eq!(
        state
            .storage
            .list_queued_turn_inputs(session_id)
            .await
            .unwrap()
            .len(),
        3
    );
    state
        .storage
        .update_turn_state(active, swage_storage::TurnState::Completed)
        .await
        .unwrap();
    let drained = swage_gateway::turn_queue::drain_queue(&state, session_id)
        .await
        .unwrap()
        .unwrap();
    let rows: Vec<(String, String)> = connection
        .prepare("SELECT state, turn_id FROM channel_inbound_messages ORDER BY rowid")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows, vec![("presented".into(), drained.to_string()); 2]);
    let messages = state.storage.list_messages_by_thread(thread).await.unwrap();
    let inputs: Vec<_> = messages
        .iter()
        .filter(|message| {
            message.role == swage_core::Role::User && message.turn_id == Some(drained)
        })
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(inputs, vec!["first", "second", "third, from HTTP"]);
    let deliveries = storage
        .list_delivery_records_by_session(session_id)
        .await
        .unwrap();
    assert_eq!(
        deliveries.len(),
        1,
        "one reply goes to each originating chat"
    );
    assert_eq!(deliveries[0].turn_id, Some(drained));
    assert_eq!(
        deliveries[0].target,
        serde_json::to_value(
            swage_gateway::channel_gateway::ChannelOrigin {
                integration: ExternalChannelIntegration::DevDm,
                account: "queue-account".into(),
                conversation: "queue-user".into()
            }
            .home_target()
        )
        .unwrap()
    );
    assert_eq!(deliveries[0].content, "all inputs answered");
}

#[tokio::test(flavor = "multi_thread")]
async fn competing_channel_turn_claim_queues_inputs_without_an_in_memory_guard() {
    let directory = tempfile::tempdir().unwrap();
    let database_path = directory.path().join("competing-channel.db");
    let storage = Arc::new(SqliteStorage::open(&database_path).unwrap());
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(MockProvider::new(vec![vec![
            StreamChunk::Delta {
                content: "all inputs answered".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]])),
        swage_config::ResolvedConfig::default(),
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let conversation =
        swage_gateway::service::ConversationService::new(storage.clone(), storage.clone())
            .create_conversation()
            .await
            .unwrap();
    let session_id = conversation.id;
    let topic = storage.general_scope().await.unwrap();
    storage
        .upsert_channel_link(NewChannelLink {
            integration: "dev_dm".into(),
            account: "queue-account".into(),
            conversation: "queue-user".into(),
            topic_id: topic.id,
            agent_id: "gateway".into(),
            session_id: Some(session_id),
            home_target: None,
        })
        .await
        .unwrap();
    let _active = swage_gateway::automated_turn::create_placeholder_turn(
        &state, session_id, "gateway", "busy",
    )
    .await
    .unwrap();
    assert!(state.occupied_sessions().await.is_empty());
    storage
        .ingest_channel_inbound(
            vec![NewChannelInboundMessage {
                integration: "dev_dm".into(),
                account: "queue-account".into(),
                conversation: "queue-user".into(),
                external_id: "race-1".into(),
                sender: "queue-user".into(),
                content: "racing input".into(),
                ..Default::default()
            }],
            "dev_dm",
            "queue-account",
            "1",
        )
        .await
        .unwrap();
    swage_gateway::channel_gateway::drain_channel_queue_checked(&state)
        .await
        .unwrap();
    let queued = storage.list_queued_turn_inputs(session_id).await.unwrap();
    assert_eq!(
        queued
            .iter()
            .map(|item| item.content.as_str())
            .collect::<Vec<_>>(),
        vec!["racing input"],
        "a lost database turn claim must queue the channel input"
    );
    assert!(
        storage
            .list_pending_channel_origins()
            .await
            .unwrap()
            .is_empty(),
        "the inbox must not retain a second waiting queue"
    );
}
