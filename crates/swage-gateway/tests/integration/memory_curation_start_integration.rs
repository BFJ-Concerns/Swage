//! A gateway started over conversations that fell quiet while it was off,
//! each already followed by a memory curator session of its own.
#![allow(clippy::unwrap_used)]

use std::{
    collections::BTreeSet,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{Json, Router, extract::State, http::header, routing::post};
use serde_json::{Value, json};
use swage_core::Role;
use swage_storage::{
    AuditStore, MessageStore, NewSession, NewThread, SessionOrigin, SessionStore, SqliteStorage,
    ThreadStore, TopicStore, fixtures,
};
use tokio::process::Command;
use uuid::Uuid;

use crate::support::{journey, scratch_tempdir, start_live_server};

const CURATOR: &str = "memory-curator";
const MODELS: [&str; 4] = ["first", "second", "third", "current"];

/// The model each turn's request named, in the order the requests arrived.
type Asked = Arc<Mutex<Vec<String>>>;

async fn answer(
    State(asked): State<Asked>,
    Json(body): Json<Value>,
) -> ([(header::HeaderName, &'static str); 1], String) {
    // A turn streams its reply; what else a model is asked, such as the
    // check of a model not used before, is no part of a pass.
    if body["stream"] == true {
        asked
            .lock()
            .unwrap()
            .push(body["model"].as_str().unwrap_or_default().to_owned());
    }
    let choice = json!({
        "delta": {"content": "Nothing here belonged in memory."},
        "finish_reason": "stop",
    });
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({ "choices": [choice] })
        ),
    )
}

fn write_config(root: &Path, provider: std::net::SocketAddr) {
    let mut config = format!(
        "[providers]\ndefault = \"local\"\n\
         [providers.entries.local]\nprotocol = \"openai\"\napi = \"chat_completions\"\nbase_url = \"http://{provider}/v1\"\n\
         [models]\ndefault = \"current\"\n"
    );
    for model in MODELS {
        config.push_str(&format!(
            "[models.entries.{model}]\nprovider_id = \"local\"\nmodel_id = \"{model}\"\n"
        ));
    }
    std::fs::write(root.join("config.toml"), config).unwrap();
}

async fn session_with_thread(
    storage: &SqliteStorage,
    agent_id: &str,
    origin: SessionOrigin,
) -> (Uuid, Uuid) {
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(NewSession {
            agent_id: agent_id.into(),
            origin,
            ..fixtures::new_session(topic.id)
        })
        .await
        .unwrap();
    let thread = ThreadStore::create(
        storage,
        NewThread {
            session_id: session.id,
            agent_id: agent_id.into(),
        },
    )
    .await
    .unwrap();
    (session.id, thread.id)
}

/// A conversation curated once on `model`, with one message said since and
/// `chosen` as the model it is on now.
async fn curated_on(storage: &SqliteStorage, model: &str, chosen: Option<&str>) -> Uuid {
    let (attended, thread) = session_with_thread(storage, "gateway", SessionOrigin::Direct).await;
    storage
        .set_session_selected_model(attended, chosen.map(str::to_owned))
        .await
        .unwrap();
    for said in ["I live in Leeds.", "I have moved to York."] {
        storage
            .append_message(fixtures::append_message(thread, Role::User, said))
            .await
            .unwrap();
    }
    let (curator, _) = session_with_thread(
        storage,
        CURATOR,
        SessionOrigin::MemoryCuration {
            attended_session_id: Some(attended),
        },
    )
    .await;
    storage
        .set_session_selected_model(curator, Some(model.into()))
        .await
        .unwrap();
    storage
        .set_session_metadata(
            attended,
            Some(json!({
                "memory_curator_session_id": curator.to_string(),
                "memory_curation_positions": { thread.to_string(): 0 },
            })),
        )
        .await
        .unwrap();
    attended
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passes_as_a_gateway_starts_run_on_the_model_each_conversation_is_on_now() {
    let root = scratch_tempdir();
    let home = scratch_tempdir();
    let asked = Asked::default();
    let provider = Router::new()
        .route("/v1/chat/completions", post(answer))
        .with_state(Arc::clone(&asked));
    let (address, provider) = start_live_server(provider).await;
    write_config(root.path(), address);

    let store = root.path().join("swage.db");
    let storage = SqliteStorage::open(&store).unwrap();
    let mut attended = BTreeSet::new();
    for (model, chosen) in [
        ("first", None),
        ("second", Some("third")),
        ("third", Some("first")),
    ] {
        attended.insert(curated_on(&storage, model, chosen).await);
    }
    rusqlite::Connection::open(&store)
        .unwrap()
        .execute(
            "UPDATE messages SET created_at = ?1",
            [(chrono::Utc::now() - chrono::Duration::hours(3)).to_rfc3339()],
        )
        .unwrap();

    let mut gateway = Command::new(env!("CARGO_BIN_EXE_swage"))
        .args(["--server-mode", "gateway", "start", "--port", "0"])
        .env("HOME", home.path())
        .env("SWAGE_HOME", root.path())
        .env("XDG_RUNTIME_DIR", home.path())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    journey(async {
        let mut curated = BTreeSet::new();
        while curated != attended {
            assert!(gateway.try_wait().unwrap().is_none(), "the gateway ended");
            for session_id in &attended {
                let passes = storage
                    .list_audit_events_by_session(*session_id)
                    .await
                    .unwrap();
                if passes
                    .iter()
                    .any(|event| event.event_kind == "memory_curated")
                {
                    curated.insert(*session_id);
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    gateway.kill().await.unwrap();
    provider.abort();

    let mut asked = asked.lock().unwrap().clone();
    asked.sort();
    assert_eq!(
        asked,
        ["current", "first", "third"],
        "one call for each pass, on its conversation's model or else the default"
    );
}
