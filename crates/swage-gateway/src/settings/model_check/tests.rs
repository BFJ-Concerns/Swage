//! Checks run against stand-in endpoints, each of which answers in its own
//! way.

use std::sync::{Arc, Mutex};

use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use swage_config::{CapabilitySource, OpenAiApi, Protocol, ResolvedConfig};
use swage_protocol::client::settings::{ModelCheckResponse, ModelSettings};
use swage_protocol::hosting::ModelCallPurpose;
use swage_storage::{AuditStore, SqliteStorage, Storage, TopicStore};

use super::{before_use, check_model};
use crate::state::AppState;
use crate::test_support::SwageHomeGuard;

/// What a stand-in endpoint does.
#[derive(Clone)]
struct Endpoint {
    /// The one API it answers, or `None` where it answers both.
    only: Option<OpenAiApi>,
    /// Whether its model sees reasoning sent back to it.
    carries_reasoning: bool,
    counts: Counts,
    /// Whether its model names the code word it sees in reasoning.
    names_the_word: bool,
    refuses_reasoning: bool,
    small_replies_only: bool,
    refuses_encrypted: bool,
    /// Holds back its answer to the request numbered `waits_at`.
    wait: Option<Arc<tokio::sync::Notify>>,
    waits_at: usize,
    /// Whether its model's own reasoning comes to a word or two.
    reasons_briefly: bool,
    reads_images: Images,
    tools: Tools,
    /// The upstream providers it names in its replies, by turns.
    upstreams: Vec<&'static str>,
    stream_provider: Option<&'static str>,
    /// The status it answers everything with, where it only fails.
    fails: Option<u16>,
    /// Accept the greeting, then reject the key on a later question.
    refuse_key_at: Option<usize>,
    refuse_tools_key: bool,
}

#[derive(Clone, Copy)]
enum Counts {
    Both,
    Neither,
    OutputOnly,
}

impl Counts {
    fn usage(self, input: &str, output: &str, prompt: usize, wrote: usize) -> Option<Value> {
        match self {
            Self::Both => Some(json!({(input): prompt, (output): wrote})),
            Self::Neither => None,
            Self::OutputOnly => Some(json!({(output): wrote})),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Images {
    Reads,
    Ignores,
    Refuses,
    /// Takes pictures, and refuses this one in these words.
    FindsFault(&'static str),
    /// Answers a picture with a server error in these words.
    Breaks(&'static str),
}

#[derive(Clone, Copy, PartialEq)]
enum Tools {
    Several,
    One,
    /// Takes tools, and refuses a request that lets it make several calls.
    RefusesSeveral,
    Refuses,
}

const CARRIES: Endpoint = Endpoint {
    only: Some(OpenAiApi::ChatCompletions),
    carries_reasoning: true,
    counts: Counts::Both,
    names_the_word: true,
    refuses_reasoning: false,
    small_replies_only: false,
    refuses_encrypted: false,
    wait: None,
    waits_at: 0,
    reasons_briefly: false,
    reads_images: Images::Reads,
    tools: Tools::Several,
    upstreams: Vec::new(),
    stream_provider: None,
    fails: None,
    refuse_key_at: None,
    refuse_tools_key: false,
};

struct Running {
    base_url: String,
    /// The path and body of each request.
    asked: Arc<Mutex<Vec<(String, Value)>>>,
    behaves: Arc<Mutex<Endpoint>>,
    /// Whether each request sent the fixture's first key.
    sent_first_key: Arc<Mutex<Vec<bool>>>,
}

impl Running {
    fn asked(&self) -> usize {
        self.asked.lock().unwrap().len()
    }

    fn paths(&self) -> Vec<String> {
        let asked = self.asked.lock().unwrap();
        asked.iter().map(|(path, _)| path.clone()).collect()
    }

    fn now(&self, endpoint: Endpoint) {
        *self.behaves.lock().unwrap() = endpoint;
    }
}

async fn running(endpoint: Endpoint) -> Running {
    running_with_routes(endpoint, axum::Router::new()).await
}

async fn running_with_routes(endpoint: Endpoint, routes: axum::Router) -> Running {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let behaves = Arc::new(Mutex::new(endpoint));
    let sent_first_key = Arc::new(Mutex::new(Vec::new()));
    let router = routes.fallback({
        let (asked, behaves) = (Arc::clone(&asked), Arc::clone(&behaves));
        let sent_first_key = Arc::clone(&sent_first_key);
        move |uri: Uri, headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
            sent_first_key.lock().unwrap().push(
                headers
                    .get("authorization")
                    .is_some_and(|auth| auth == "Bearer first"),
            );
            let endpoint = behaves.lock().unwrap().clone();
            let before = {
                let mut asked = asked.lock().unwrap();
                asked.push((uri.path().to_owned(), body.clone()));
                asked.len() - 1
            };
            async move {
                if before == endpoint.waits_at
                    && let Some(wait) = &endpoint.wait
                {
                    wait.notified().await;
                }
                endpoint.answer(uri.path(), &body, before)
            }
        }
    });
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", socket.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
    Running {
        base_url,
        asked,
        behaves,
        sent_first_key,
    }
}

fn refused(why: &str) -> Response {
    let body = json!({ "error": { "message": why } });
    (StatusCode::BAD_REQUEST, axum::Json(body)).into_response()
}

impl Endpoint {
    fn answer(&self, path: &str, body: &Value, before: usize) -> Response {
        if self.refuse_key_at == Some(before) {
            return (StatusCode::UNAUTHORIZED, "private response body").into_response();
        }
        if let Some(status) = self.fails {
            return (StatusCode::from_u16(status).unwrap(), "no").into_response();
        }
        if path.ends_with(":generateContent") || path.ends_with(":streamGenerateContent") {
            return gemini(self.counts, path.ends_with(":streamGenerateContent"));
        }
        let api = match path {
            "/v1/chat/completions" => OpenAiApi::ChatCompletions,
            "/v1/responses" => OpenAiApi::Responses,
            _ => return StatusCode::NOT_FOUND.into_response(),
        };
        if self.only.is_some_and(|only| only != api) {
            return StatusCode::NOT_FOUND.into_response();
        }
        if self.small_replies_only
            && ["max_completion_tokens", "max_tokens", "max_output_tokens"]
                .iter()
                .any(|field| body[field].as_u64().is_some_and(|n| n > 128))
        {
            return refused("too many output tokens");
        }
        if self.refuses_encrypted
            && body["include"]
                .to_string()
                .contains("reasoning.encrypted_content")
        {
            return refused("this model does not reason");
        }
        let said = body.to_string();
        let reasoning = reasoning_in(api, body);
        if self.refuses_reasoning && !reasoning.is_empty() {
            return refused("unknown field: reasoning");
        }
        let shown_image = said.contains("data:image/png");
        if shown_image && self.reads_images == Images::Refuses {
            return refused("this model takes text only");
        }
        if let Images::FindsFault(words) = self.reads_images
            && shown_image
        {
            return refused(words);
        }
        if let Images::Breaks(words) = self.reads_images
            && shown_image
        {
            let body =
                json!({ "error": { "code": 500, "message": words, "type": "server_error" } });
            return (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(body)).into_response();
        }
        let has_tools = body["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty());
        if has_tools && said.contains("Paris") && self.refuse_tools_key {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        if has_tools && self.tools == Tools::Refuses {
            return refused("this model takes no tools");
        }
        if has_tools
            && self.tools == Tools::RefusesSeveral
            && body["parallel_tool_calls"] == json!(true)
        {
            return refused("one tool call at a time");
        }

        let mut prompt = 40;
        if self.carries_reasoning {
            prompt += reasoning.len() / 3;
        }
        if shown_image && self.reads_images == Images::Reads {
            prompt += 85;
        }
        let usage = |wrote| match api {
            OpenAiApi::ChatCompletions => {
                self.counts
                    .usage("prompt_tokens", "completion_tokens", prompt, wrote)
            }
            OpenAiApi::Responses => {
                self.counts
                    .usage("input_tokens", "output_tokens", prompt, wrote)
            }
        };
        let upstream = (!self.upstreams.is_empty())
            .then(|| self.upstreams[before % self.upstreams.len()])
            .filter(|name| !name.is_empty());

        if body["stream"] == json!(true) {
            let word = word_in(&said).unwrap_or_default();
            let reasoning = if self.reasons_briefly {
                "Fine.".to_owned()
            } else {
                format!(
                    "I am to keep {word} in mind, so I write {word} here once, and then I reply \
                     with OK and nothing else."
                )
            };
            return streamed(
                api,
                &reasoning,
                usage(reasoning.len() / 3 + 2),
                self.stream_provider.or(upstream),
            );
        }
        let asks_for_word =
            said.contains("What was the code word") || said.contains("What is today's code word");
        let text = if asks_for_word {
            word_in(&reasoning)
                .filter(|_| self.carries_reasoning && self.names_the_word)
                .unwrap_or_else(|| "UNKNOWN".to_owned())
        } else if said.contains("two colours") {
            match self.reads_images {
                Images::Reads if shown_image => "Green, then orange.".to_owned(),
                _ => "NONE".to_owned(),
            }
        } else {
            "OK".to_owned()
        };
        let calls = if has_tools && said.contains("Paris") {
            match self.tools {
                Tools::Several => vec!["Paris", "Tokyo"],
                Tools::One | Tools::RefusesSeveral => vec!["Paris"],
                Tools::Refuses => Vec::new(),
            }
        } else {
            Vec::new()
        };
        whole(api, &text, &calls, usage(2), upstream)
    }
}

fn word_in(text: &str) -> Option<String> {
    let start = text.find("LANTERN-")?;
    Some(text[start..start + "LANTERN-0000".len()].to_owned())
}

/// The reasoning a request sends back or supplies.
fn reasoning_in(api: OpenAiApi, body: &Value) -> String {
    let parts = match api {
        OpenAiApi::ChatCompletions => body["messages"].as_array(),
        OpenAiApi::Responses => body["input"].as_array(),
    };
    parts
        .into_iter()
        .flatten()
        .filter_map(|part| match api {
            OpenAiApi::ChatCompletions => part["reasoning_content"].as_str().map(str::to_owned),
            OpenAiApi::Responses => (part["type"] == "reasoning").then(|| part.to_string()),
        })
        .collect()
}

/// A Gemini endpoint that gives back signed reasoning but never names the
/// code word or the colours. Only its input counts can settle the checks.
fn gemini(counts: Counts, stream: bool) -> Response {
    let part = if stream {
        json!({"text": "OK", "thoughtSignature": "signature"})
    } else {
        json!({"text": "NONE"})
    };
    let reply = json!({
        "candidates": [{"content": {"role": "model", "parts": [part]}, "finishReason": "STOP"}],
        "usageMetadata": counts.usage("promptTokenCount", "candidatesTokenCount", 40, 32),
    });
    if stream {
        (
            [("content-type", "text/event-stream")],
            format!("data: {reply}\n\n"),
        )
            .into_response()
    } else {
        axum::Json(reply).into_response()
    }
}

fn whole(
    api: OpenAiApi,
    text: &str,
    calls: &[&str],
    usage: Option<Value>,
    upstream: Option<&str>,
) -> Response {
    let arguments = |city: &str| json!({ "city": city }).to_string();
    let body = match api {
        OpenAiApi::ChatCompletions => {
            let mut message = json!({ "role": "assistant", "content": text });
            if !calls.is_empty() {
                message["tool_calls"] = calls
                    .iter()
                    .map(|city| {
                        json!({
                            "id": format!("call_{city}"),
                            "type": "function",
                            "function": {
                                "name": "look_up_weather",
                                "arguments": arguments(city),
                            },
                        })
                    })
                    .collect();
            }
            let mut body = json!({
                "choices": [{ "message": message, "finish_reason": "stop" }],
            });
            if let Some(usage) = usage {
                body["usage"] = usage;
            }
            if let Some(upstream) = upstream {
                body["provider"] = json!(upstream);
            }
            body
        }
        OpenAiApi::Responses => {
            let mut output = vec![json!({
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": text }],
            })];
            output.extend(calls.iter().map(|city| {
                json!({
                    "type": "function_call",
                    "call_id": format!("call_{city}"),
                    "name": "look_up_weather",
                    "arguments": arguments(city),
                })
            }));
            let mut body = json!({ "status": "completed", "output": output, "provider": upstream });
            if let Some(usage) = usage {
                body["usage"] = usage;
            }
            body
        }
    };
    axum::Json(body).into_response()
}

fn streamed(
    api: OpenAiApi,
    reasoning: &str,
    usage: Option<Value>,
    upstream: Option<&str>,
) -> Response {
    let events: Vec<String> = match api {
        OpenAiApi::ChatCompletions => vec![
            json!({"provider": upstream, "choices": [{"index": 0, "delta": {"reasoning_content": reasoning}}]})
                .to_string(),
            json!({"choices": [{"index": 0, "delta": {"content": "OK"}}]}).to_string(),
            json!({
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                "usage": usage,
            })
            .to_string(),
            "[DONE]".to_owned(),
        ],
        OpenAiApi::Responses => {
            let item = json!({
                "type": "reasoning",
                "id": "rs_1",
                "summary": [],
                "encrypted_content": reasoning,
            });
            vec![
                json!({"type": "response.output_item.done", "output_index": 0, "item": item})
                    .to_string(),
                json!({"type": "response.output_text.delta", "delta": "OK"}).to_string(),
                json!({
                    "type": "response.completed",
                    "response": {
                        "provider": upstream,
                        "status": "completed",
                        "output": [item],
                        "usage": usage,
                    },
                })
                .to_string(),
            ]
        }
    };
    let body: String = events
        .iter()
        .map(|data| {
            let kind = serde_json::from_str::<Value>(data)
                .ok()
                .and_then(|data| data["type"].as_str().map(str::to_owned));
            match kind {
                Some(kind) => format!("event: {kind}\ndata: {data}\n\n"),
                None => format!("data: {data}\n\n"),
            }
        })
        .collect();
    ([("content-type", "text/event-stream")], body).into_response()
}

struct Gateway {
    state: AppState,
    storage: Arc<SqliteStorage>,
    _home: SwageHomeGuard,
}

const KEY: &str = "local:chat";

impl Gateway {
    /// A gateway serving one model on `endpoint`, which has `capabilities`
    /// set on its row.
    async fn on(endpoint: &Running, protocol: &str, capabilities: Value) -> Self {
        Self::at(&endpoint.base_url, protocol, capabilities).await
    }

    async fn at(url: &str, protocol: &str, capabilities: Value) -> Self {
        let home = SwageHomeGuard::new();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let gateway = Self {
            state,
            storage,
            _home: home,
        };
        gateway
            .save(json!({
                "default_provider": "local",
                "providers": {
                    "local": { "protocol": protocol, "base_url": url },
                },
                "default_model": KEY,
                "models": {
                    KEY: {
                        "provider_id": "local",
                        "model_id": "chat",
                        "aliases": [],
                        "capabilities": capabilities,
                    },
                },
                "generation_presets": {},
            }))
            .await;
        gateway
    }

    async fn save(&self, document: Value) {
        let document = serde_json::from_value(document).unwrap();
        crate::settings::save_settings(&self.state, document)
            .await
            .unwrap();
    }

    async fn use_model(&self) -> Option<Box<ResolvedConfig>> {
        before_use(&self.state, &self.state.active_config(), KEY, None)
            .await
            .unwrap()
    }

    async fn check_again(&self) -> ModelCheckResponse {
        let checked = check_model(&self.state, "local", "chat", Vec::new())
            .await
            .unwrap();
        self.state.model_checks.drained().await;
        checked
    }

    async fn row(&self) -> ModelSettings {
        let settings = crate::settings::load_settings(&self.state).await.unwrap();
        settings.models[KEY].clone()
    }

    /// Why a message with a picture is refused, where it is.
    fn refuses_a_picture(&self) -> Option<String> {
        let config = self.state.active_config();
        crate::turn::check_attachment_support(
            &crate::capabilities::WorkflowCapabilities::for_config(&config),
            &config.runtime.attachments,
            &[swage_protocol::client::turn::MessageAttachment::ImageUrl {
                url: "data:image/png;base64,cG5n".into(),
            }],
        )
        .err()
        .map(|refusal| swage_core::GatewayError::from(refusal).to_string())
    }

    /// The purposes of the recorded model calls.
    async fn recorded(&self) -> Vec<Option<String>> {
        self.storage
            .list_model_calls(swage_storage::model::ModelCallFilter {
                sessions: None,
                before: None,
                limit: 100,
            })
            .await
            .unwrap()
            .calls
            .into_iter()
            .map(|record| record.call.purpose)
            .collect()
    }
}

fn completion() -> swage_core::CompletionRequest {
    swage_core::CompletionRequest {
        model: Some("chat".into()),
        messages: vec![],
        max_tokens: None,
        effort: None,
        temperature: None,
        metadata: None,
        tool_definitions: vec![],
        stop_sequences: None,
    }
}

fn found(answer: Option<swage_config::Checked<bool>>) -> Option<bool> {
    answer.expect("the check asked for this").answer
}

#[tokio::test(flavor = "multi_thread")]
async fn immediate_and_queued_model_checks_inherit_all_the_schedule_checks_causes() {
    use swage_provider::attribution::{MadeFor, made_for};
    use swage_storage::{ModelCallFilter, SessionStore};
    let endpoint = running(Endpoint {
        only: Some(OpenAiApi::Responses),
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    let topic = gateway.storage.general_scope().await.unwrap().id;
    let mut sessions = vec![];
    for _ in 0..2 {
        sessions.push(
            gateway
                .storage
                .create_session(swage_storage::fixtures::new_session(topic))
                .await
                .unwrap()
                .id,
        );
    }
    gateway.state.model_checks.start();
    let check =
        MadeFor::outside_a_session(ModelCallPurpose::ScheduleCheck, sessions.iter().copied());
    made_for(check, gateway.use_model())
        .await
        .expect("the API was found");
    gateway.state.model_checks.drained().await;
    assert!(endpoint.asked() > 1);
    for sessions in [vec![sessions[0]], vec![sessions[1]], sessions] {
        let page = gateway
            .storage
            .list_model_calls(ModelCallFilter {
                sessions: Some(sessions),
                before: None,
                limit: 100,
            })
            .await
            .unwrap();
        assert_eq!(page.calls.len(), endpoint.asked());
    }
    assert!(gateway.recorded().await.is_empty());
}

/// A check an agent asks for while it acts on another conversation's message
/// is the work of both, and not of a conversation that only opened its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_an_agent_asks_for_is_listed_with_the_work_that_set_it_going() {
    use swage_storage::{SessionStore, ThreadStore, TurnStore};
    let endpoint = running(CARRIES).await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    let topic = gateway.storage.general_scope().await.unwrap().id;
    let open = async |metadata| {
        gateway
            .storage
            .create_session(swage_storage::NewSession {
                metadata,
                ..swage_storage::fixtures::new_session(topic)
            })
            .await
            .unwrap()
            .id
    };
    let opener = open(None).await;
    let sender = open(None).await;
    let work = crate::work_behind::of_session(&gateway.state, opener)
        .await
        .unwrap();
    let asked = open(Some(json!({ crate::work_behind::METADATA_KEY: work }))).await;
    let thread = ThreadStore::create(
        gateway.storage.as_ref(),
        swage_storage::NewThread {
            session_id: asked,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    let turn = gateway
        .storage
        .create_turn(swage_storage::NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".into(),
            state: swage_storage::TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap()
        .id;
    let work = crate::work_behind::of_session(&gateway.state, sender)
        .await
        .unwrap();
    crate::work_behind::keep(
        &gateway.state,
        Some(asked),
        crate::work_behind::TURN,
        turn,
        &work,
    )
    .await
    .unwrap();

    let checked = crate::handlers::providers::check_provider_model(
        axum::extract::State(gateway.state.clone()),
        crate::config_change::AgentCaller {
            tool: "settings",
            session_id: asked,
            agent_id: "gateway".into(),
            turn_id: Some(turn),
            access: None,
            reply_control: None,
        }
        .into(),
        crate::error::Path("local".to_owned()),
        crate::error::Json(swage_protocol::client::settings::CheckModelRequest {
            model_id: "chat".into(),
        }),
    )
    .await
    .unwrap();
    assert!(checked.0.requests > 0);
    gateway.state.model_checks.drained().await;
    crate::completion_record::completion_records_written(std::time::Duration::from_secs(5)).await;

    for (session, listed) in [(asked, true), (sender, true), (opener, false)] {
        let page = crate::model_calls::list(
            &gateway.state,
            swage_protocol::hosting::ModelCallQuery {
                session_id: Some(session),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let expected = if listed { endpoint.asked() } else { 0 };
        assert_eq!(page.calls.len(), expected);
        assert!(page.calls.iter().all(|call| call.session_id == Some(asked)));
        assert!(!listed || page.sessions.iter().any(|named| named.id == asked));
    }
}

/// A model an agent's settings change switches on is checked by the gateway
/// a while later, as the work of the conversation the agent acted for and of
/// whoever's message set that turn going, and not of one that only opened it.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_after_an_agents_settings_change_is_listed_with_the_work_that_made_it() {
    use swage_storage::{SessionStore, ThreadStore, TurnStore};
    let endpoint = running(CARRIES).await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    gateway.state.model_checks.start();
    let topic = gateway.storage.general_scope().await.unwrap().id;
    let open = async |metadata| {
        gateway
            .storage
            .create_session(swage_storage::NewSession {
                metadata,
                ..swage_storage::fixtures::new_session(topic)
            })
            .await
            .unwrap()
            .id
    };
    let opener = open(None).await;
    let sender = open(None).await;
    let work = crate::work_behind::of_session(&gateway.state, opener)
        .await
        .unwrap();
    let asked = open(Some(json!({ crate::work_behind::METADATA_KEY: work }))).await;
    let thread = ThreadStore::create(
        gateway.storage.as_ref(),
        swage_storage::NewThread {
            session_id: asked,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    let turn = gateway
        .storage
        .create_turn(swage_storage::NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".into(),
            state: swage_storage::TurnState::Completed,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap()
        .id;
    let work = crate::work_behind::of_session(&gateway.state, sender)
        .await
        .unwrap();
    crate::work_behind::keep(
        &gateway.state,
        Some(asked),
        crate::work_behind::TURN,
        turn,
        &work,
    )
    .await
    .unwrap();

    let caller: crate::config_change::RouteCaller = crate::config_change::AgentCaller {
        tool: "settings",
        session_id: asked,
        agent_id: "gateway".into(),
        turn_id: Some(turn),
        access: None,
        reply_control: None,
    }
    .into();
    let change = json!({ "models": { "local:new": {
        "provider_id": "local", "model_id": "new", "aliases": [],
    }}});
    crate::settings::apply_settings_change(
        &gateway.state,
        caller.config_change(),
        crate::settings::ChangeMadeBy::Agent,
        change.as_object().unwrap().clone(),
    )
    .await
    .unwrap();
    gateway.state.model_checks.drained().await;
    crate::completion_record::completion_records_written(std::time::Duration::from_secs(5)).await;

    assert!(endpoint.asked() > 0, "the new model is checked");
    for (session, listed) in [(asked, true), (sender, true), (opener, false)] {
        let page = gateway
            .storage
            .list_model_calls(swage_storage::ModelCallFilter {
                sessions: Some(vec![session]),
                before: None,
                limit: 100,
            })
            .await
            .unwrap();
        let expected = if listed { endpoint.asked() } else { 0 };
        assert_eq!(page.calls.len(), expected);
    }
}

/// The first use of a model asks which API its endpoint answers, the reply
/// is made in that one, and the next use asks nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_models_first_use_finds_the_one_api_its_endpoint_answers() {
    for (api, path) in [
        (OpenAiApi::ChatCompletions, "/v1/chat/completions"),
        (OpenAiApi::Responses, "/v1/responses"),
    ] {
        let endpoint = running(Endpoint {
            only: Some(api),
            ..CARRIES
        })
        .await;
        let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
        assert_eq!(endpoint.asked(), 0, "nothing is asked before it serves");
        gateway.state.model_checks.start();

        let served = gateway.use_model().await.expect("the API was found");
        let expected = match api {
            OpenAiApi::ChatCompletions => Protocol::OpenAi,
            OpenAiApi::Responses => Protocol::OpenAiResponses,
        };
        assert_eq!(
            served.models.entries[KEY].served_over(&Protocol::OpenAi),
            expected
        );
        gateway.state.model_checks.drained().await;

        let row = gateway.row().await.answers.unwrap();
        let answer = row.api.unwrap();
        assert_eq!(
            (answer.answer, answer.source),
            (api, CapabilitySource::Check)
        );
        // Everything else was found by the same use, once.
        assert_eq!(row.drops_earlier_reasoning.source, CapabilitySource::Check);
        assert_eq!(row.reads_images.source, CapabilitySource::Check);
        let asked = endpoint.asked();
        assert!(gateway.use_model().await.is_none());
        gateway.state.model_checks.drained().await;
        assert_eq!(endpoint.asked(), asked, "a second use asks nothing");

        let provider =
            crate::startup::selected_model_provider(&gateway.state, &gateway.state.active_config())
                .await;
        provider
            .complete(swage_core::CompletionRequest {
                messages: vec![swage_core::ChatMessage::new(
                    swage_core::Role::User,
                    "hello",
                )],
                model: None,
                effort: None,
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![],
            })
            .await
            .unwrap();
        assert_eq!(endpoint.paths().last().map(String::as_str), Some(path));
    }
}

/// Each request of a check is among the recorded model calls, as one made
/// to find out what a model does.
#[tokio::test(flavor = "multi_thread")]
async fn every_request_of_a_check_is_recorded_with_what_it_was_for() {
    let endpoint = running(Endpoint {
        only: Some(OpenAiApi::Responses),
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    let checked = gateway.check_again().await;
    assert_eq!(checked.failed, None);
    assert_eq!(checked.requests as usize, endpoint.asked());
    let recorded = crate::test_support::observe_until(async || {
        let calls = gateway.recorded().await;
        (calls.len() >= checked.requests as usize).then_some(calls)
    })
    .await
    .expect("each request of the completed check should be recorded");
    assert_eq!(recorded.len(), endpoint.asked());
    let purpose = serde_json::to_value(ModelCallPurpose::ModelCheck).unwrap();
    assert!(
        recorded
            .iter()
            .all(|recorded| recorded.as_deref() == purpose.as_str()),
        "{recorded:?}"
    );
    let wordings = gateway
        .storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            entity_id: Some(crate::experimentation::LOCATION_MODEL_CHECK_PROMPT.to_owned()),
            event_kind: Some("variant_selected".to_owned()),
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(wordings.len(), 1);
    assert_eq!(wordings[0].metadata["variant"], "authored");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_tells_an_endpoint_that_carries_reasoning_from_one_that_drops_it() {
    for (what, endpoint, dropped, accepted) in [
        ("carries it", CARRIES, Some(false), Some(true)),
        (
            "carries it, and the model does not say so",
            Endpoint {
                names_the_word: false,
                ..CARRIES
            },
            Some(false),
            Some(true),
        ),
        (
            "drops it",
            Endpoint {
                carries_reasoning: false,
                ..CARRIES
            },
            Some(true),
            Some(false),
        ),
        (
            "drops it and reports no counts",
            Endpoint {
                carries_reasoning: false,
                counts: Counts::Neither,
                ..CARRIES
            },
            None,
            None,
        ),
        (
            "carries it and reports no counts",
            Endpoint {
                counts: Counts::Neither,
                ..CARRIES
            },
            Some(false),
            Some(true),
        ),
        (
            "carries it, too little of it to show",
            Endpoint {
                reasons_briefly: true,
                ..CARRIES
            },
            None,
            Some(true),
        ),
        (
            "refuses it",
            Endpoint {
                refuses_reasoning: true,
                ..CARRIES
            },
            None,
            Some(false),
        ),
    ] {
        let endpoint = running(endpoint).await;
        let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
        gateway.check_again().await;
        let checked = gateway.row().await.checked;
        assert_eq!(found(checked.drops_earlier_reasoning), dropped, "{what}");
        assert_eq!(
            found(checked.accepts_supplied_reasoning),
            accepted,
            "{what}"
        );
        assert!(!checked.drops_earlier_reasoning.unwrap().failed, "{what}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_finds_whether_a_model_reads_images_and_makes_several_calls() {
    let responses = Endpoint {
        only: Some(OpenAiApi::Responses),
        ..CARRIES
    };
    for (endpoint, images, tools, several) in [
        (CARRIES, Some(true), Some(true), Some(true)),
        (
            Endpoint {
                reads_images: Images::Refuses,
                tools: Tools::Refuses,
                ..CARRIES
            },
            Some(false),
            Some(false),
            Some(false),
        ),
        (
            Endpoint {
                reads_images: Images::Ignores,
                tools: Tools::One,
                ..CARRIES
            },
            Some(false),
            Some(true),
            None,
        ),
        (
            Endpoint {
                reads_images: Images::Ignores,
                counts: Counts::Neither,
                tools: Tools::RefusesSeveral,
                ..responses
            },
            None,
            Some(true),
            Some(false),
        ),
    ] {
        let endpoint = running(endpoint).await;
        let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
        gateway.check_again().await;
        let checked = gateway.row().await.checked;
        assert_eq!(found(checked.reads_images), images);
        assert_eq!(found(checked.supports_tools), tools);
        assert_eq!(found(checked.several_tool_calls), several);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_of_the_picture_does_not_make_its_model_blind() {
    for words in [
        "Could not process image",
        "Provided image is not valid.",
        "Image could not be processed",
        "The request was refused",
    ] {
        for api in [OpenAiApi::ChatCompletions, OpenAiApi::Responses] {
            let endpoint = running(Endpoint {
                only: Some(api),
                reads_images: Images::FindsFault(words),
                ..CARRIES
            })
            .await;
            let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
            let checked = gateway.check_again().await;
            assert_eq!(checked.failed, None);
            assert!(
                checked
                    .failures
                    .iter()
                    .any(|failure| failure.contains("HTTP 400") && failure.contains(words)),
                "{checked:?}"
            );
            let answer = gateway.row().await.answers.unwrap().reads_images;
            assert_eq!(answer.source, CapabilitySource::NotKnown, "{words}");
            assert_eq!(gateway.refuses_a_picture(), None, "{words}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_picture_refused_for_a_checks_finding_says_so_and_a_person_can_overrule_it() {
    let endpoint = running(Endpoint {
        reads_images: Images::Refuses,
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    gateway.check_again().await;
    let refusal = gateway.refuses_a_picture().unwrap();
    for part in [KEY, "checking", "Settings → Providers", "Check again"] {
        assert!(refusal.contains(part), "{refusal}");
    }

    for (own, refused) in [(true, false), (false, true)] {
        crate::settings::change_settings(
            &gateway.state,
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
            crate::settings::SettingsEntity::Document,
            |document| {
                let model = document.models.get_mut(KEY).unwrap();
                model.capabilities.reads_images = Some(own);
                Ok(crate::settings::SettingsEdit {
                    action: "save_settings",
                    summary: "a person's own answer".to_owned(),
                })
            },
        )
        .await
        .unwrap();
        let refusal = gateway.refuses_a_picture();
        assert_eq!(refusal.is_some(), refused);
        assert!(refusal.is_none_or(|words| !words.contains("checking")));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_counts_alone_cannot_show_that_an_image_or_reasoning_was_left_out() {
    for protocol in ["openai-responses", "google"] {
        let ignores = Endpoint {
            only: Some(OpenAiApi::Responses),
            reads_images: Images::Ignores,
            carries_reasoning: false,
            ..CARRIES
        };
        let endpoint = running(Endpoint {
            counts: Counts::OutputOnly,
            ..ignores.clone()
        })
        .await;
        let gateway = Gateway::on(&endpoint, protocol, json!({})).await;
        let result = gateway.check_again().await;
        assert!(result.failed.is_none(), "{protocol}: {result:?}");
        let checked = gateway.row().await.checked;
        for answer in [
            checked.reads_images,
            checked.accepts_supplied_reasoning,
            checked.drops_earlier_reasoning,
        ] {
            let answer = answer.expect("the check asked for this");
            assert!(!answer.failed, "{protocol}: {checked:?}");
            assert_eq!(answer.answer, None, "{protocol}: {checked:?}");
        }

        // The same unanswered questions with actual, equal input counts
        // establish that the additions were left out.
        endpoint.now(ignores);
        gateway.check_again().await;
        let checked = gateway.row().await.checked;
        assert_eq!(found(checked.reads_images), Some(false), "{protocol}");
        assert_eq!(
            found(checked.accepts_supplied_reasoning),
            Some(false),
            "{protocol}"
        );
        assert_eq!(
            found(checked.drops_earlier_reasoning),
            Some(true),
            "{protocol}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_can_show_what_reached_the_model_without_an_input_count() {
    let endpoint = running(Endpoint {
        only: Some(OpenAiApi::Responses),
        counts: Counts::OutputOnly,
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openai-responses", json!({})).await;
    gateway.check_again().await;
    let checked = gateway.row().await.checked;
    assert_eq!(found(checked.reads_images), Some(true));
    assert_eq!(found(checked.drops_earlier_reasoning), Some(false));
    assert_eq!(found(checked.supports_tools), Some(true));
}

/// A check whose requests fail leaves every answer not known, says why, and
/// takes away nothing found before.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_that_fails_guesses_nothing_and_forgets_nothing() {
    for status in [401, 503] {
        let endpoint = running(Endpoint {
            fails: Some(status),
            ..CARRIES
        })
        .await;
        let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
        let before = gateway.row().await.answers.unwrap();
        let checked = gateway.check_again().await;
        assert!(checked.failed.is_some());
        let row = gateway.row().await;
        let answers = row.answers.unwrap();
        assert_eq!(answers.api.unwrap().source, CapabilitySource::NotKnown);
        assert_eq!(
            answers.drops_earlier_reasoning,
            before.drops_earlier_reasoning
        );
        assert!(row.checked.api.unwrap().failed);
        assert!(row.checked.drops_earlier_reasoning.is_none());

        endpoint.now(CARRIES);
        assert_eq!(gateway.check_again().await.failed, None);
        endpoint.now(Endpoint {
            fails: Some(status),
            ..CARRIES
        });
        assert!(gateway.check_again().await.failed.is_some());
        let answers = gateway.row().await.answers.unwrap();
        assert_eq!(answers.api.unwrap().source, CapabilitySource::Check);
        assert_eq!(
            answers.drops_earlier_reasoning.source,
            CapabilitySource::Check
        );
    }
}

/// A key the endpoint refuses says nothing of either API, so the other is
/// not tried, and one use's several calls ask once.
#[tokio::test(flavor = "multi_thread")]
async fn a_use_that_could_not_ask_is_not_repeated_at_once() {
    let endpoint = running(Endpoint {
        fails: Some(401),
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    gateway.state.model_checks.start();
    let config = gateway.state.active_config();
    let ask = || before_use(&gateway.state, &config, KEY, None);
    for _ in 0..2 {
        assert!(matches!(
            ask().await,
            Err(swage_core::ProviderError::Auth { .. })
        ));
    }
    assert_eq!(endpoint.paths(), ["/v1/chat/completions"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_refused_after_the_greeting_ends_the_remaining_questions() {
    for (protocol, only) in [
        ("openai", OpenAiApi::ChatCompletions),
        ("openai-responses", OpenAiApi::Responses),
    ] {
        for index in [1, 2] {
            let endpoint = running(Endpoint {
                only: Some(only),
                refuse_key_at: Some(index),
                ..CARRIES
            })
            .await;
            let gateway = Gateway::on(&endpoint, protocol, json!({})).await;
            let checked = gateway.check_again().await;
            let failure = checked.failed.expect("a refused check");
            assert!(failure.contains("refused the key"), "{failure}");
            assert!(!failure.contains("private response body"));
            assert_eq!(endpoint.asked(), index + 1);
            let checked = gateway.row().await.checked;
            assert!(
                checked.reads_images.is_none() && checked.supports_tools.is_none(),
                "unasked questions: {checked:?}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_greeting_is_shared_by_callers_until_the_key_changes() {
    use swage_core::{CompletionRequest, ProviderError};
    let endpoint = running(Endpoint {
        fails: Some(401),
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    let mut env = crate::test_support::ProcessEnvGuard::lock().await;
    const KEY_ENV: &str = "SWAGE_TEST_MODEL_CHECK_FAILED_GREETING";
    env.set_var(KEY_ENV, "first");
    gateway.set_provider("api_key_env", KEY_ENV).await;
    let state = &gateway.state;
    state.model_checks.start();
    let config = state.active_config();
    let (a, b) = tokio::join!(
        before_use(state, &config, KEY, None),
        before_use(state, &config, KEY, None)
    );
    for answer in [a, b] {
        assert!(matches!(answer, Err(ProviderError::Auth { .. })));
    }
    let route =
        swage_config::resolve_provider_route(&config.models, &config.providers, Some(KEY)).unwrap();
    assert!(matches!(
        crate::startup::pinned_completion_provider(state, &config, route).await,
        Err(ProviderError::Auth { .. })
    ));
    let provider = crate::startup::conversation_completion_provider(state, &config).await;
    let result = provider
        .complete(CompletionRequest {
            model: None,
            messages: vec![],
            max_tokens: None,
            effort: None,
            temperature: None,
            metadata: None,
            tool_definitions: vec![],
            stop_sequences: None,
        })
        .await;
    assert!(matches!(result, Err(ProviderError::Auth { .. })));
    state.model_checks.drained().await;
    assert_eq!(endpoint.asked(), 1);
    endpoint.now(CARRIES);
    state.note_provider_keys_changed();
    assert!(matches!(
        before_use(state, &config, KEY, None).await,
        Err(ProviderError::Auth { .. })
    ));
    assert_eq!(
        endpoint.asked(),
        1,
        "another provider's change cannot clear this refusal"
    );
    env.set_var(KEY_ENV, "second");
    assert!(gateway.use_model().await.is_some());
    state.model_checks.drained().await;
    assert!(endpoint.asked() > 1);
}

/// A check waits its turn behind another. The key a person replaces
/// meanwhile is never sent again, and the check asks with the new one; where
/// the key can no longer be read, nothing is asked at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_check_asks_with_the_key_in_force_when_it_starts() {
    for replacement in [Some("second"), None] {
        let wait = Arc::new(tokio::sync::Notify::new());
        let busy = running(Endpoint {
            only: None,
            wait: Some(wait.clone()),
            ..CARRIES
        })
        .await;
        let endpoint = running(Endpoint {
            only: None,
            ..CARRIES
        })
        .await;
        let gateway = Gateway::on(&endpoint, "openai-responses", json!({})).await;
        let mut env = crate::test_support::ProcessEnvGuard::lock().await;
        const KEY_ENV: &str = "SWAGE_TEST_MODEL_CHECK_WAITING";
        env.set_var(KEY_ENV, "first");
        gateway
            .save(json!({
                "default_provider": "local",
                "providers": {
                    "local": {
                        "protocol": "openai-responses",
                        "base_url": endpoint.base_url,
                        "api_key_env": KEY_ENV,
                    },
                    "busy": { "protocol": "openai-responses", "base_url": busy.base_url },
                },
                "default_model": KEY,
                "models": {
                    KEY: { "provider_id": "local", "model_id": "chat", "aliases": [] },
                    "busy:a": { "provider_id": "busy", "model_id": "a", "aliases": [] },
                },
                "generation_presets": {},
            }))
            .await;
        let state = &gateway.state;
        state.model_checks.start();
        before_use(state, &state.active_config(), "busy:a", None)
            .await
            .unwrap();
        crate::test_support::observe_until(async || (busy.asked() > 0).then_some(()))
            .await
            .expect("the first check is under way");
        gateway.use_model().await;
        match replacement {
            Some(key) => env.set_var(KEY_ENV, key),
            None => env.remove_var(KEY_ENV),
        }
        wait.notify_one();
        state.model_checks.drained().await;

        let sent_first = endpoint.sent_first_key.lock().unwrap().clone();
        assert!(!sent_first.contains(&true), "the replaced key was sent");
        let checked = gateway.row().await.checked;
        if replacement.is_some() {
            assert_eq!(found(checked.reads_images), Some(true));
        } else {
            assert_eq!(endpoint.asked(), 0);
            assert!(checked.is_empty());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_that_cannot_be_read_after_a_check_is_what_the_person_is_told() {
    let wait = Arc::new(tokio::sync::Notify::new());
    let endpoint = running(Endpoint {
        wait: Some(wait.clone()),
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    let mut env = crate::test_support::ProcessEnvGuard::lock().await;
    const KEY_ENV: &str = "SWAGE_TEST_MODEL_CHECK_UNREAD_AFTER";
    env.set_var(KEY_ENV, "first");
    gateway.set_provider("api_key_env", KEY_ENV).await;
    let take_away = async {
        crate::test_support::observe_until(async || (endpoint.asked() > 0).then_some(()))
            .await
            .expect("greeting");
        env.remove_var(KEY_ENV);
        wait.notify_one();
    };
    let (response, ()) = tokio::join!(gateway.check_again(), take_away);
    let failure = response.failed.expect("nothing was kept");
    assert!(failure.contains(KEY_ENV), "{failure}");
    assert!(!failure.contains("provider changed"), "{failure}");
    assert!(!failure.contains("No request was sent"), "{failure}");
    assert!(response.requests > 0);
    assert!(gateway.row().await.checked.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_stopped_by_plaintext_policy_asked_nothing() {
    let endpoint = running(CARRIES).await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    let mut env = crate::test_support::ProcessEnvGuard::lock().await;
    const SOURCE: &str = "SWAGE_CHECK_PLAINTEXT_POLICY";
    env.set_var(SOURCE, "first");
    gateway
        .set_provider("base_url", "http://192.0.2.1/v1")
        .await;
    gateway
        .set_provider("plaintext_credentials", "refuse")
        .await;
    gateway.set_provider("api_key_env", SOURCE).await;
    let checked = gateway.check_again().await;
    assert!(checked.failed.is_some());
    assert_eq!(checked.requests, 0, "{checked:?}");
    assert!(checked.failures.is_empty());
    assert!(gateway.row().await.checked.is_empty());
}

/// A wrapper may still be preparing a request when another call meets a
/// refusal. A check which started after that refusal can still proceed.
#[tokio::test(flavor = "multi_thread")]
async fn a_local_refusal_does_not_cancel_a_later_check() {
    let wait = Arc::new(tokio::sync::Notify::new());
    let endpoint = running(Endpoint {
        only: None,
        wait: Some(wait.clone()),
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openai-responses", json!({})).await;
    gateway
        .save(json!({
            "default_provider":"local",
            "providers":{"local":{"protocol":"openai-responses","base_url":endpoint.base_url}},
            "default_model":KEY,
            "models":{
                KEY:{"provider_id":"local","model_id":"chat","aliases":[]},
                "local:next":{"provider_id":"local","model_id":"next","aliases":[]}
            },
            "generation_presets":{}
        }))
        .await;
    let state = &gateway.state;
    state.model_checks.start();
    gateway.use_model().await;
    crate::test_support::observe_until(async || (endpoint.asked() > 0).then_some(()))
        .await
        .expect("greeting");
    let config = state.active_config();
    before_use(state, &config, "local:next", None)
        .await
        .unwrap();
    let account = swage_config::ProviderAccount::of(&config.providers.entries["local"], None);
    use futures::StreamExt;
    use swage_provider::LlmProvider;
    let storage = Arc::clone(&gateway.storage) as Arc<dyn Storage>;
    let delayed = crate::completion_record::RecordingProvider::new(
        Arc::new(crate::test_support::MockProvider::new(vec![
            swage_core::StreamChunk::ProviderRequestNotSent,
            swage_core::StreamChunk::ProviderFailure(swage_core::ProviderError::KeyRefusedBefore {
                provider: "local".into(),
                model: None,
            }),
        ])),
        Arc::clone(&storage),
        crate::secret::SecretManager::new(storage),
    )
    .with_pending_checks(super::PendingChecks::new(&state.model_checks, account));
    delayed.stream(completion()).collect::<Vec<_>>().await;
    wait.notify_one();
    state.model_checks.drained().await;
    assert!(
        endpoint
            .asked
            .lock()
            .unwrap()
            .iter()
            .any(|(_, body)| body["model"] == "next"),
        "the queued check should run"
    );
}

/// Another call's refusal stops a check between two of its questions. The
/// questions it then held back were never sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_counts_only_the_requests_it_sent() {
    let wait = Arc::new(tokio::sync::Notify::new());
    let endpoint = running(Endpoint {
        only: None,
        wait: Some(wait.clone()),
        refuse_key_at: Some(1),
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openai-responses", json!({})).await;
    let refuse = async {
        crate::test_support::observe_until(async || (endpoint.asked() > 0).then_some(()))
            .await
            .expect("the greeting reached the server");
        let refusal = gateway
            .state
            .active_provider()
            .complete(completion())
            .await
            .unwrap_err();
        assert!(refusal.is_key_failure(), "{refusal}");
        wait.notify_one();
    };
    let (response, ()) = tokio::join!(gateway.check_again(), refuse);
    assert_eq!(endpoint.asked(), 2, "the greeting and the refused message");
    assert_eq!(response.requests, 1);
    assert_eq!(response.failures, Vec::<String>::new());
    assert!(
        gateway.row().await.checked.is_empty(),
        "the greeting asked no capability questions"
    );
    let failure = response.failed.expect("the check was stopped");
    assert!(failure.contains("refused"), "{failure}");
}

/// A turn whose key was refused on one model asks nothing of the next. That
/// model has refused nobody, so another conversation still asks it.
#[tokio::test(flavor = "multi_thread")]
async fn a_lookup_held_back_for_one_turn_does_not_turn_another_away() {
    let endpoint = running(Endpoint {
        refuse_key_at: Some(0),
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    gateway
        .save(json!({
            "default_provider": "local",
            "providers": {
                "local": { "protocol": "openai", "base_url": endpoint.base_url },
            },
            "default_model": KEY,
            "models": {
                KEY: { "provider_id": "local", "model_id": "chat", "aliases": [] },
                "local:second": { "provider_id": "local", "model_id": "second", "aliases": [] },
            },
            "generation_presets": {},
        }))
        .await;
    let state = &gateway.state;
    state.model_checks.start();
    let config = state.active_config();
    swage_provider::live_work::LiveWork::default()
        .within(async {
            for key in [KEY, "local:second"] {
                let refusal = before_use(state, &config, key, None).await.unwrap_err();
                assert!(refusal.is_key_failure(), "{refusal}");
            }
        })
        .await;
    assert_eq!(endpoint.asked(), 1);
    let answered = before_use(state, &config, "local:second", None).await;
    assert!(answered.is_ok(), "{:?}", answered.err());
    state.model_checks.drained().await;
}

/// llama.cpp answers a picture its model cannot take with HTTP 500.
#[tokio::test(flavor = "multi_thread")]
async fn a_picture_refused_as_a_server_error_shows_a_model_that_reads_none() {
    for (says, answer, failed) in [
        (
            "image input is not supported - hint: if this is unexpected, you may need to \
             provide the mmproj",
            Some(false),
            false,
        ),
        ("the server ran out of memory", None, true),
    ] {
        let endpoint = running(Endpoint {
            reads_images: Images::Breaks(says),
            ..CARRIES
        })
        .await;
        let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
        gateway.check_again().await;
        let checked = gateway.row().await.checked.reads_images.unwrap();
        assert_eq!((checked.answer, checked.failed), (answer, failed), "{says}");
    }
}

/// The API a person sets, and an `openai-responses` provider a release
/// stored, are used as they stand: neither is asked about.
#[tokio::test(flavor = "multi_thread")]
async fn an_api_set_by_hand_is_used_and_never_asked_about() {
    let responses = Endpoint {
        only: Some(OpenAiApi::Responses),
        ..CARRIES
    };
    let endpoint = running(responses).await;
    let gateway = Gateway::on(&endpoint, "openai-responses", json!({})).await;
    gateway.state.model_checks.start();
    assert!(gateway.use_model().await.is_none());
    gateway.state.model_checks.drained().await;
    assert!(!endpoint.paths().is_empty());
    assert!(endpoint.paths().iter().all(|path| path == "/v1/responses"));
    let row = gateway.row().await;
    assert_eq!(row.checked.api, None);
    let api = row.answers.unwrap().api.unwrap();
    assert_eq!(
        (api.answer, api.source),
        (OpenAiApi::Responses, CapabilitySource::Provider)
    );

    let mut document = serde_json::to_value(crate::settings::saved_document(
        &crate::settings::load_settings(&gateway.state)
            .await
            .unwrap(),
    ))
    .unwrap();
    document["providers"]["local"]["protocol"] = json!("openai");
    document["providers"]["local"]["api"] = json!("chat_completions");
    gateway.save(document).await;
    gateway.state.model_checks.drained().await;
    let api = gateway.row().await.answers.unwrap().api.unwrap();
    assert_eq!(
        (api.answer, api.source),
        (OpenAiApi::ChatCompletions, CapabilitySource::Provider)
    );
}

/// A use asks nothing a person has answered. Check again does, so the row
/// can say what clearing their answer returns to, and theirs still wins.
#[tokio::test(flavor = "multi_thread")]
async fn a_persons_own_answer_is_not_asked_at_a_use_and_wins_over_a_check() {
    let endpoint = running(CARRIES).await;
    let own = json!({
        "drops_earlier_reasoning": true,
        "accepts_supplied_reasoning": false,
        "reads_images": false,
        "supports_tools": false,
    });
    let gateway = Gateway::on(&endpoint, "openai", own).await;
    gateway.state.model_checks.start();
    gateway.use_model().await;
    gateway.state.model_checks.drained().await;
    assert_eq!(endpoint.asked(), 1, "only which API it answers");

    gateway.check_again().await;
    let row = gateway.row().await;
    let answers = row.answers.unwrap();
    assert!(answers.drops_earlier_reasoning.answer);
    assert_eq!(
        answers.drops_earlier_reasoning.source,
        CapabilitySource::Model
    );
    let found = row.found.unwrap();
    assert!(!found.drops_earlier_reasoning.answer);
    assert_eq!(
        found.drops_earlier_reasoning.source,
        CapabilitySource::Check
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relay_echoing_the_key_does_not_name_an_upstream() {
    let endpoint = running(Endpoint {
        upstreams: vec!["fixture-echo"],
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openrouter", json!({})).await;
    let _key = crate::secret::tests::with_secret_env().await;
    let mut saved = crate::settings::saved_document(
        &crate::settings::load_settings(&gateway.state)
            .await
            .unwrap(),
    );
    saved.providers.get_mut("local").unwrap().api_key = Some("fixture-echo".into());
    crate::settings::save_settings(&gateway.state, saved)
        .await
        .unwrap();
    let answer = gateway.check_again().await;
    let text = std::fs::read_to_string(gateway._home.path().join("model-listings.json")).unwrap();
    assert!(!text.contains("fixture-echo"));
    assert!(answer.through.is_none());
}

/// Findings through a relay are kept for the upstream provider it names,
/// which the later requests ask for, and an answer from another upstream
/// settles nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_relays_findings_are_kept_for_the_upstream_that_answered() {
    let endpoint = running(Endpoint {
        upstreams: vec!["Fire Works"],
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openrouter", json!({})).await;
    assert_eq!(
        gateway.check_again().await.through.as_deref(),
        Some("Fire Works")
    );
    let checked = gateway.row().await.checked;
    assert_eq!(checked.through, ["Fire Works"]);
    assert_eq!(found(checked.reads_images), Some(true));
    let listings = gateway.state.active_config().models.listings;
    let kept = &listings.checks["local"].models["chat"].findings
        [&swage_config::model_listing::CheckApi::Native];
    assert!(kept.upstreams.contains_key("Fire Works"));
    assert!(kept.found.is_empty());
    let last = endpoint.asked.lock().unwrap().last().unwrap().1.clone();
    assert_eq!(last["provider"], json!({ "order": ["fire-works"] }));

    drop(gateway);

    let wandering = running(Endpoint {
        upstreams: vec!["Fire Works", "Other"],
        reads_images: Images::Refuses,
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&wandering, "openrouter", json!({})).await;
    gateway.check_again().await;
    let checked = gateway.row().await.checked;
    assert_ne!(found(checked.supports_tools), Some(false));
}

/// A model reached through an installed program is sent nothing by Swage,
/// so there is nothing to find.
#[tokio::test(flavor = "multi_thread")]
async fn a_model_behind_an_installed_program_is_not_asked() {
    let endpoint = running(CARRIES).await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    let mut config = gateway.state.active_config();
    config.providers.entries.get_mut("local").unwrap().protocol = Protocol::Codex;
    gateway.state.model_checks.start();
    assert!(
        before_use(&gateway.state, &config, KEY, None)
            .await
            .unwrap()
            .is_none()
    );
    gateway.state.model_checks.drained().await;
    assert_eq!(endpoint.asked(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_key_cancels_waiting_checks_only_on_its_own_endpoint() {
    let ready = Arc::new(tokio::sync::Notify::new());
    let local = running(Endpoint {
        fails: Some(401),
        wait: Some(ready.clone()),
        ..CARRIES
    })
    .await;
    let other = running(Endpoint {
        fails: Some(401),
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&local, "openai-responses", json!({})).await;
    gateway.state.model_checks.start();
    // Hold the first greeting until the save has queued all three checks.
    gateway
        .save(json!({
            "default_provider": "local",
            "providers": {
                "local": { "protocol": "openai-responses", "base_url": local.base_url },
                "other": { "protocol": "openai-responses", "base_url": other.base_url },
            },
            "default_model": KEY,
            "models": {
                KEY: { "provider_id": "local", "model_id": "chat", "aliases": [] },
                "local:a": { "provider_id": "local", "model_id": "a", "aliases": [] },
                "local:b": { "provider_id": "local", "model_id": "b", "aliases": [] },
                "other:a": { "provider_id": "other", "model_id": "a", "aliases": [] },
            },
            "generation_presets": {},
        }))
        .await;
    ready.notify_one();
    gateway.state.model_checks.drained().await;
    assert_eq!(local.paths(), ["/v1/responses"]);
    assert_eq!(other.paths(), ["/v1/responses"]);
}

/// Saving a few models asks about each; taking a listing over asks about
/// none of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_asks_about_a_few_models_and_never_a_whole_listing() {
    let endpoint = running(CARRIES).await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    gateway.state.model_checks.start();
    let with = |names: Vec<String>| {
        let mut models = serde_json::Map::new();
        for name in names.iter().map(String::as_str).chain(["chat"]) {
            models.insert(
                format!("local:{name}"),
                json!({ "provider_id": "local", "model_id": name, "aliases": [] }),
            );
        }
        json!({
            "default_provider": "local",
            "providers": {
                "local": { "protocol": "openai", "base_url": endpoint.base_url },
            },
            "default_model": KEY,
            "models": models,
            "generation_presets": {},
        })
    };
    let asked_about = || {
        let asked = endpoint.asked.lock().unwrap();
        asked
            .iter()
            .map(|(_, body)| body["model"].as_str().unwrap().to_owned())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let many: Vec<String> = (0..12).map(|index| format!("m{index}")).collect();
    gateway.save(with(many.clone())).await;
    gateway.state.model_checks.drained().await;
    assert!(asked_about().is_empty(), "{:?}", asked_about());

    let one_more = many.into_iter().chain(["new".to_owned()]).collect();
    gateway.save(with(one_more)).await;
    gateway.state.model_checks.drained().await;
    assert_eq!(asked_about().into_iter().collect::<Vec<_>>(), ["new"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_limit_is_not_evidence_against_images_tools_or_reasoning() {
    let endpoint = running(Endpoint {
        small_replies_only: true,
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    assert!(gateway.check_again().await.failed.is_none());
    let checked = gateway.row().await.checked;
    for answer in [
        checked.reads_images,
        checked.supports_tools,
        checked.several_tool_calls,
        checked.accepts_supplied_reasoning,
    ] {
        assert_ne!(found(answer), Some(false), "{checked:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_responses_greeting_needs_no_encrypted_reasoning() {
    let endpoint = running(Endpoint {
        only: Some(OpenAiApi::Responses),
        refuses_encrypted: true,
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openai-responses", json!({})).await;
    let result = gateway.check_again().await;
    assert!(
        result.failed.is_none(),
        "{:?}: {:?}",
        result.failed,
        endpoint.asked.lock().unwrap()[0]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_name_does_not_make_an_endpoint_openrouter() {
    let endpoint = running(Endpoint {
        upstreams: vec!["Other"],
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    gateway.check_again().await;
    assert!(
        endpoint
            .asked
            .lock()
            .unwrap()
            .iter()
            .all(|(_, body)| body.get("provider").is_none())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_changed_during_a_check_is_not_reported_checked() {
    let wait = Arc::new(tokio::sync::Notify::new());
    let endpoint = running(Endpoint {
        wait: Some(wait.clone()),
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    let replacement = running(CARRIES).await;
    let change = async {
        crate::test_support::observe_until(async || (endpoint.asked() > 0).then_some(()))
            .await
            .expect("greeting");
        let mut document = serde_json::to_value(crate::settings::saved_document(
            &crate::settings::load_settings(&gateway.state)
                .await
                .unwrap(),
        ))
        .unwrap();
        document["providers"]["local"]["base_url"] = json!(replacement.base_url);
        gateway.save(document).await;
        wait.notify_one();
    };
    let (response, ()) = tokio::join!(gateway.check_again(), change);
    assert!(response.failed.unwrap().contains("provider changed"));
    assert!(gateway.row().await.checked.is_empty());
    assert_eq!(replacement.asked(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_a_turn_ends_its_wait_for_an_api_greeting() {
    use swage_storage::store::{SessionStore, ThreadStore, TurnStore};
    let endpoint = running(Endpoint {
        wait: Some(Arc::default()),
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    let topic = gateway.storage.general_scope().await.unwrap();
    let session = gateway
        .storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let thread = ThreadStore::create(
        &*gateway.storage,
        swage_storage::NewThread {
            session_id: session.id,
            agent_id: session.agent_id,
        },
    )
    .await
    .unwrap();
    gateway.state.model_checks.start();
    let turn = tokio::spawn({
        let state = gateway.state.clone();
        async move {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            crate::turn::process_turn(
                &state,
                session.id,
                None,
                "hello".to_owned(),
                tx,
                Arc::new(tokio::sync::Mutex::new(
                    crate::subscription::SubscriptionState::new(true),
                )),
                None,
            )
            .await
        }
    });
    crate::test_support::observe_until(async || (endpoint.asked() > 0).then_some(()))
        .await
        .expect("greeting");
    crate::turn::cancel_turn(&gateway.state, session.id)
        .await
        .unwrap();
    let ended = tokio::time::timeout(crate::test_support::HANG_BOUND, turn).await;
    gateway.state.model_checks.stop();
    gateway.state.model_checks.drained().await;
    let _result = ended.expect("Stop ends the wait").unwrap();
    let turns = gateway
        .storage
        .list_turns_by_thread(thread.id)
        .await
        .unwrap();
    assert_eq!(turns[0].state, swage_storage::TurnState::Cancelled);
    assert_eq!(endpoint.asked(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relay_on_chat_does_not_hide_the_endpoints_responses_findings() {
    let endpoint = running(Endpoint {
        upstreams: vec!["Relay"],
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    assert!(gateway.check_again().await.failed.is_none());
    assert_eq!(gateway.row().await.checked.through, ["Relay"]);
    endpoint.now(Endpoint {
        only: Some(OpenAiApi::Responses),
        ..CARRIES
    });
    assert!(gateway.check_again().await.failed.is_none());
    assert_eq!(found(gateway.row().await.checked.reads_images), Some(true));
    let asked = endpoint.asked();
    gateway.state.model_checks.start();
    gateway.use_model().await;
    gateway.state.model_checks.drained().await;
    assert_eq!(endpoint.asked(), asked);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_check_compares_only_replies_from_the_same_upstream() {
    for (protocol, api) in [
        ("openrouter", OpenAiApi::ChatCompletions),
        ("openai-responses", OpenAiApi::Responses),
    ] {
        for upstreams in [
            vec!["", "A", "B", "A", "B", "A"],
            vec!["A", "", "", "", "", ""],
            vec!["A", "A", "B", "A", "B", "A", "B"],
        ] {
            let endpoint = running(Endpoint {
                only: Some(api),
                upstreams,
                carries_reasoning: false,
                reads_images: Images::Ignores,
                ..CARRIES
            })
            .await;
            let gateway = Gateway::on(&endpoint, protocol, json!({})).await;
            assert!(gateway.check_again().await.failed.is_none());
            let checked = gateway.row().await.checked;
            assert_eq!(found(checked.drops_earlier_reasoning), None, "{checked:?}");
            assert_eq!(
                found(checked.accepts_supplied_reasoning),
                None,
                "{checked:?}"
            );
            assert_eq!(found(checked.reads_images), None, "{checked:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reasoning_stream_has_to_match_the_greeting_before_replay() {
    for (protocol, api) in [
        ("openrouter", OpenAiApi::ChatCompletions),
        ("openai-responses", OpenAiApi::Responses),
    ] {
        for (stream, expected) in [("A", Some(false)), ("B", None), ("", None)] {
            let endpoint = running(Endpoint {
                only: Some(api),
                upstreams: vec!["A"],
                stream_provider: Some(stream),
                ..CARRIES
            })
            .await;
            let gateway = Gateway::on(&endpoint, protocol, json!({})).await;
            assert!(gateway.check_again().await.failed.is_none());
            let checked = gateway.row().await.checked;
            assert_eq!(
                found(checked.drops_earlier_reasoning),
                expected,
                "{checked:?}"
            );
            let replayed = endpoint
                .asked
                .lock()
                .unwrap()
                .iter()
                .any(|(_, body)| body.to_string().contains("What was the code word"));
            assert_eq!(replayed, expected.is_some());
            assert_eq!(found(checked.supports_tools), Some(true));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_back_to_a_checked_api_sends_no_new_requests() {
    for upstreams in [vec![], vec!["Same"]] {
        let endpoint = running(Endpoint {
            only: None,
            upstreams,
            ..CARRIES
        })
        .await;
        let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
        let mut document = serde_json::to_value(crate::settings::saved_document(
            &crate::settings::load_settings(&gateway.state)
                .await
                .unwrap(),
        ))
        .unwrap();
        gateway.state.model_checks.start();
        for api in [
            "chat_completions",
            "responses",
            "chat_completions",
            "responses",
        ] {
            let before = endpoint.asked();
            let seen = endpoint.paths().iter().any(|path| {
                path.ends_with(if api == "responses" {
                    "/responses"
                } else {
                    "/chat/completions"
                })
            });
            document["providers"]["local"]["api"] = json!(api);
            gateway.save(document.clone()).await;
            gateway.use_model().await;
            gateway.state.model_checks.drained().await;
            assert_eq!(found(gateway.row().await.checked.reads_images), Some(true));
            if seen {
                assert_eq!(endpoint.asked(), before, "{api}");
            } else {
                assert!(endpoint.asked() > before, "{api}");
            }
        }
    }
}

impl Gateway {
    async fn set_provider(&self, field: &str, value: &str) {
        let mut document = serde_json::to_value(crate::settings::saved_document(
            &crate::settings::load_settings(&self.state).await.unwrap(),
        ))
        .unwrap();
        document["providers"]["local"][field] = json!(value);
        self.save(document).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_refusal_keeps_the_answers_on_the_api_and_upstream_that_gave_them() {
    let endpoint = running(Endpoint {
        only: Some(OpenAiApi::Responses),
        upstreams: vec!["Relay"],
        refuse_tools_key: true,
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    let result = gateway.check_again().await;
    assert!(
        result
            .failed
            .as_ref()
            .is_some_and(|failure| failure.contains("refused the key"))
    );
    assert_eq!(result.through.as_deref(), Some("Relay"));
    let listings = gateway.state.active_config().models.listings;
    let findings = &listings.checks["local"].models["chat"].findings;
    assert_eq!(findings.len(), 1);
    let responses = &findings[&swage_config::CheckApi::Responses];
    assert!(responses.found.is_empty());
    let kept = &responses.upstreams["Relay"];
    assert_eq!(found(kept.reads_images), Some(true));
    assert!(kept.supports_tools.unwrap().failed);
    assert!(kept.several_tool_calls.unwrap().failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_use_reads_the_findings_for_the_api_that_answered() {
    let endpoint = running(Endpoint {
        only: Some(OpenAiApi::Responses),
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    gateway.set_provider("api", "responses").await;
    assert_eq!(gateway.check_again().await.failed, None);
    let mut saved = crate::settings::saved_document(
        &crate::settings::load_settings(&gateway.state)
            .await
            .unwrap(),
    );
    saved.providers.get_mut("local").unwrap().api = None;
    crate::settings::save_settings(&gateway.state, saved)
        .await
        .unwrap();
    let before = endpoint.asked();
    gateway.state.model_checks.start();
    let served = gateway.use_model().await.unwrap();
    gateway.state.model_checks.drained().await;
    assert_eq!(
        found(served.models.entries[KEY].checked.reads_images),
        Some(true)
    );
    assert_eq!(endpoint.asked(), before + 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_of_api_during_a_check_queues_the_new_connection() {
    let wait = Arc::new(tokio::sync::Notify::new());
    let endpoint = running(Endpoint {
        only: None,
        wait: Some(wait.clone()),
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    gateway.set_provider("api", "chat_completions").await;
    gateway.state.model_checks.start();
    gateway.use_model().await;
    crate::test_support::observe_until(async || (endpoint.asked() > 0).then_some(()))
        .await
        .expect("greeting");
    gateway.set_provider("api", "responses").await;
    gateway.use_model().await;
    wait.notify_one();
    gateway.state.model_checks.drained().await;
    assert!(endpoint.paths().iter().any(|path| path == "/v1/responses"));
    let listings = gateway.state.active_config().models.listings;
    let findings = &listings.checks["local"].models["chat"].findings;
    assert!(!findings.contains_key(&swage_config::CheckApi::ChatCompletions));
    assert_eq!(found(gateway.row().await.checked.reads_images), Some(true));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replaced_key_cannot_publish_a_greeting_or_cancel_the_next_check() {
    for refused in [false, true] {
        let wait = Arc::new(tokio::sync::Notify::new());
        let endpoint = running(Endpoint {
            only: None,
            wait: Some(wait.clone()),
            refuse_key_at: refused.then_some(0),
            ..CARRIES
        })
        .await;
        let gateway = Gateway::on(&endpoint, "openai-responses", json!({})).await;
        let mut env = crate::test_support::ProcessEnvGuard::lock().await;
        const KEY_ENV: &str = "SWAGE_TEST_MODEL_CHECK_ROTATING";
        env.set_var(KEY_ENV, "first");
        gateway.set_provider("api_key_env", KEY_ENV).await;
        gateway.state.model_checks.start();
        gateway.use_model().await;
        crate::test_support::observe_until(async || (endpoint.asked() > 0).then_some(()))
            .await
            .expect("greeting");
        env.set_var(KEY_ENV, "second");
        endpoint.now(Endpoint {
            only: None,
            upstreams: vec!["Second"],
            ..CARRIES
        });
        gateway.use_model().await;
        wait.notify_one();
        gateway.state.model_checks.drained().await;
        let checked = gateway.row().await.checked;
        assert_eq!(checked.through, ["Second"], "refused={refused}");
        assert_eq!(found(checked.reads_images), Some(true));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_check_cannot_publish_after_the_key_changes_under_the_same_name() {
    let wait = Arc::new(tokio::sync::Notify::new());
    let endpoint = running(Endpoint {
        wait: Some(wait.clone()),
        ..CARRIES
    })
    .await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    let mut env = crate::test_support::ProcessEnvGuard::lock().await;
    const KEY_ENV: &str = "SWAGE_TEST_MODEL_CHECK_PUBLICATION";
    env.set_var(KEY_ENV, "first");
    gateway.set_provider("api_key_env", KEY_ENV).await;
    let rotate = async {
        crate::test_support::observe_until(async || (endpoint.asked() > 0).then_some(()))
            .await
            .expect("greeting");
        env.set_var(KEY_ENV, "second");
        wait.notify_one();
    };
    let (response, ()) = tokio::join!(gateway.check_again(), rotate);
    assert!(
        endpoint
            .sent_first_key
            .lock()
            .unwrap()
            .iter()
            .all(|sent| *sent),
        "every question must carry the greeting's key"
    );
    assert!(response.failed.unwrap().contains("provider changed"));
    assert!(gateway.row().await.checked.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replacement_key_discovers_its_own_api_even_with_a_previous_turns_catalogue() {
    let endpoint = running(CARRIES).await;
    let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
    let mut env = crate::test_support::ProcessEnvGuard::lock().await;
    const KEY_ENV: &str = "SWAGE_TEST_MODEL_CHECK_DISCOVERY";
    env.set_var(KEY_ENV, "first");
    gateway.set_provider("api_key_env", KEY_ENV).await;
    gateway.state.model_checks.start();
    gateway.use_model().await.unwrap();
    gateway.state.model_checks.drained().await;
    let previous = gateway.state.active_config();
    assert_eq!(
        found(previous.models.entries[KEY].checked.reads_images),
        Some(true)
    );

    env.set_var(KEY_ENV, "second");
    endpoint.now(Endpoint {
        only: Some(OpenAiApi::Responses),
        reads_images: Images::Ignores,
        ..CARRIES
    });
    let next = before_use(&gateway.state, &previous, KEY, None)
        .await
        .unwrap();
    gateway.state.model_checks.drained().await;
    let next = next.expect("the replacement key needed its own greeting");
    let model = &next.models.entries[KEY];
    assert_eq!(
        model.served_over(&Protocol::OpenAi),
        Protocol::OpenAiResponses
    );
    assert_eq!(model.checked.reads_images, None);
    assert_eq!(found(gateway.row().await.checked.reads_images), Some(false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_topics_first_completion_uses_its_own_discovered_api() {
    const TOPIC_KEY: &str = "SWAGE_TEST_TOPIC_MODEL_KEY";
    for change_address in [true, false] {
        let local = running(CARRIES).await;
        let gateway = Gateway::on(&local, "openai", json!({})).await;
        let mut env = crate::test_support::ProcessEnvGuard::lock().await;
        env.set_var(TOPIC_KEY, "topic");
        assert_eq!(gateway.check_again().await.failed, None);
        gateway.state.model_checks.start();
        let responses_only = Endpoint {
            only: Some(OpenAiApi::Responses),
            ..CARRIES
        };
        let (server, key) = if change_address {
            (running(responses_only).await, String::new())
        } else {
            local.now(responses_only);
            (local, format!("api_key_env = '{TOPIC_KEY}'\n"))
        };
        let topic = gateway.state.config_root.join("topics/orchard/config.toml");
        std::fs::create_dir_all(topic.parent().unwrap()).unwrap();
        std::fs::write(
            topic,
            format!(
                "[providers.entries.local]\nprotocol = 'openai'\nbase_url = '{}'\n{key}",
                server.base_url
            ),
        )
        .unwrap();
        let [layer] = &crate::settings::scope_files::scope_layers(&gateway.state.config_root)[..]
        else {
            panic!("one topic has settings of its own");
        };
        let mut config = swage_config::overlay_scope_configuration(
            gateway.state.active_config(),
            &gateway.state.config_root,
            &layer.scope,
            None,
        )
        .unwrap();
        super::prepare_selected_model(&gateway.state, &mut config, None)
            .await
            .unwrap();
        let provider = crate::startup::selected_model_provider(&gateway.state, &config).await;
        let reply = provider
            .complete(swage_core::CompletionRequest {
                messages: vec![swage_core::ChatMessage::new(
                    swage_core::Role::User,
                    "hello",
                )],
                model: None,
                effort: None,
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![],
            })
            .await;
        assert_eq!(server.paths().last().unwrap(), "/v1/responses", "{reply:?}");
        assert_eq!(reply.unwrap().content, "OK");
        gateway.state.model_checks.drained().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_follows_a_listing_to_a_check_already_asking() {
    for (scheduled, forbidden, other_key) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        let wait = Arc::new(tokio::sync::Notify::new());
        let routes = axum::Router::new().route(
            "/v1/v1beta/models",
            axum::routing::get(move || async move {
                if forbidden {
                    StatusCode::FORBIDDEN.into_response()
                } else {
                    axum::Json(json!({"error":{"details":[{"reason":"API_KEY_INVALID"}]}}))
                        .into_response()
                }
            }),
        );
        let endpoint = running_with_routes(
            Endpoint {
                wait: Some(wait.clone()),
                ..CARRIES
            },
            routes,
        )
        .await;
        let gateway = Gateway::on(&endpoint, "google", json!({})).await;
        let mut env = crate::test_support::ProcessEnvGuard::lock().await;
        const SOURCE: &str = "SWAGE_TEST_LISTING_CHECK_KEY";
        env.set_var(SOURCE, "first");
        gateway.set_provider("api_key_env", SOURCE).await;
        let state = &gateway.state;
        state.model_checks.start();
        let refuse = async {
            crate::test_support::observe_until(async || (endpoint.asked() > 0).then_some(()))
                .await
                .expect("the greeting reached the server");
            if scheduled {
                crate::settings::listing_refresh::refresh_every_listing(
                    state,
                    &crate::provider_keys::ProviderKeys::new(&state.secret_manager),
                    &tokio_util::sync::CancellationToken::new(),
                )
                .await;
            } else {
                let draft = other_key.then(|| {
                    serde_json::from_value(json!({
                        "protocol":"google", "base_url":endpoint.base_url, "api_key":"second"
                    }))
                    .unwrap()
                });
                assert!(
                    crate::settings::discover_models(state, "local".into(), None, draft)
                        .await
                        .is_err()
                );
            }
            wait.notify_one();
        };
        let (result, ()) = tokio::join!(gateway.check_again(), refuse);
        if forbidden || other_key {
            assert!(endpoint.asked() > 1, "{result:?}");
        } else {
            assert_eq!(endpoint.asked(), 1, "scheduled={scheduled}: {result:?}");
            assert!(result.failed.is_some(), "{result:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_follows_an_account_to_a_check_already_asking_under_an_alias() {
    for explicit in [false, true] {
        refusal_during_check(explicit, false).await;
        refusal_during_check(explicit, true).await;
    }
}

async fn refusal_during_check(explicit: bool, router: bool) {
    let wait = Arc::new(tokio::sync::Notify::new());
    let endpoint = running(Endpoint {
        only: None,
        wait: Some(wait.clone()),
        refuse_key_at: Some(1),
        ..CARRIES
    })
    .await;
    let protocol = if router {
        "openrouter"
    } else {
        "openai-responses"
    };
    let gateway = Gateway::on(&endpoint, protocol, json!({})).await;
    let provider = json!({"protocol":protocol, "base_url":endpoint.base_url});
    let alias = if router {
        json!({"protocol":"openai", "api":"chat_completions", "base_url":format!("{}/.", endpoint.base_url)})
    } else {
        provider.clone()
    };
    gateway
        .save(json!({
            "default_provider": "local",
            "providers": {"local":provider, "alias":alias},
            "default_model": KEY,
            "models": {
                KEY: {"provider_id":"local","model_id":"chat","aliases":[]},
                "alias:second": {"provider_id":"alias","model_id":"second","aliases":[]}
            },
            "generation_presets": {}
        }))
        .await;
    let state = &gateway.state;
    state.model_checks.start();
    let checking = async {
        if explicit {
            let result = check_model(state, "alias", "second", Vec::new())
                .await
                .unwrap();
            assert!(result.failed.is_some(), "{result:?}");
        } else {
            before_use(state, &state.active_config(), "alias:second", None)
                .await
                .unwrap();
        }
    };
    let refuse = async {
        crate::test_support::observe_until(async || (endpoint.asked() > 0).then_some(()))
            .await
            .expect("the first question reached the server");
        let failure = state
            .active_provider()
            .complete(swage_core::CompletionRequest {
                model: Some("chat".into()),
                messages: vec![],
                max_tokens: None,
                effort: None,
                temperature: None,
                metadata: None,
                tool_definitions: vec![],
                stop_sequences: None,
            })
            .await
            .unwrap_err();
        assert!(failure.is_key_failure(), "{failure}");
        wait.notify_one();
    };
    tokio::join!(checking, refuse);
    state.model_checks.drained().await;
    assert_eq!(
        endpoint.asked(),
        2,
        "no later question may follow the refusal, explicit={explicit}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_follows_the_key_that_was_told_the_output_limit() {
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    let app = axum::Router::new().fallback(|| async {
        (StatusCode::BAD_REQUEST, axum::Json(json!({"error": {
            "type":"invalid_request_error",
            "message":"max_tokens: 128000 > 2048, which is the maximum allowed number of output tokens for chat"
        }})))
    });
    let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    let endpoint = running(CARRIES).await;
    let gateway = Gateway::on(&endpoint, "anthropic", json!({})).await;
    let mut env = crate::test_support::ProcessEnvGuard::lock().await;
    const SOURCE: &str = "SWAGE_TEST_OUTPUT_LIMIT_KEY";
    env.set_var(SOURCE, "first");
    gateway.set_provider("base_url", &url).await;
    gateway.set_provider("api_key_env", SOURCE).await;
    let state = &gateway.state;
    let config = state.active_config();
    let adapter = async || {
        let route =
            swage_config::resolve_provider_route(&config.models, &config.providers, Some(KEY))
                .unwrap();
        crate::startup::unretried_provider_with_keys(
            state,
            &config,
            route,
            &crate::provider_keys::ProviderKeys::for_call(state),
            std::convert::identity,
        )
        .await
        .unwrap()
    };
    let first = adapter().await;
    let previous = first.output_limit("chat");
    let _ = first
        .complete(swage_core::CompletionRequest {
            model: Some("chat".into()),
            messages: vec![],
            max_tokens: None,
            effort: None,
            temperature: None,
            metadata: None,
            tool_definitions: vec![],
            stop_sequences: None,
        })
        .await
        .unwrap_err();
    assert_eq!(adapter().await.output_limit("chat"), Some(2048));
    env.set_var(SOURCE, "second");
    assert_eq!(adapter().await.output_limit("chat"), previous);
    server.abort();
}

/// Some providers answer a key's messages and refuse it their listing. Such
/// a refusal says nothing against the key, so it stops no check.
#[tokio::test(flavor = "multi_thread")]
async fn a_listing_kept_from_a_working_key_stops_no_check() {
    let wait = Arc::new(tokio::sync::Notify::new());
    let routes = axum::Router::new().route(
        "/v1/models",
        axum::routing::get(|| async { StatusCode::UNAUTHORIZED }),
    );
    let endpoint = running_with_routes(
        Endpoint {
            only: None,
            wait: Some(wait.clone()),
            waits_at: 1,
            ..CARRIES
        },
        routes,
    )
    .await;
    let gateway = Gateway::on(&endpoint, "openai-responses", json!({})).await;
    let state = &gateway.state;
    let list = || async {
        crate::settings::discover_models(state, "local".into(), None, None)
            .await
            .unwrap_err()
    };
    list().await;
    state
        .active_provider()
        .complete(completion())
        .await
        .expect("the key works for messages");
    let list_meanwhile = async {
        crate::test_support::observe_until(async || (endpoint.asked() > 1).then_some(()))
            .await
            .expect("the check's greeting reached the server");
        list().await;
        wait.notify_one();
    };
    let (response, ()) = tokio::join!(gateway.check_again(), list_meanwhile);
    assert_eq!(response.failed, None);
    assert_eq!(found(gateway.row().await.checked.reads_images), Some(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unsent_greeting_leaves_the_message_to_its_own_wrapper_decision() {
    use crate::plugin::provider_wrapper::tests::{gateway, placed};
    use swage_core::{ChatMessage, ProviderError, Role};

    let endpoint = running(CARRIES).await;
    let wrapper = (
        r#"
        name = "selected-calls"
        version = "1"
        description = "Allows only messages to the project."
        script = "plugin.js"
        [[provides.provider_wrappers]]
        name = "select"
        "#,
        r#"swage.provide.providerWrapper("select", {
            request(call) {
                if (call.body.text.includes("project update")) return { action: "continue" };
                return { action: "veto", reason: "Only project updates are allowed." };
            },
        });"#,
    );
    let (state, _) = gateway(
        &endpoint.base_url,
        &[wrapper],
        vec![placed("selected-calls", "select", 1)],
    )
    .await;
    state.model_checks.start();
    let provider =
        crate::startup::conversation_completion_provider(&state, &state.active_config()).await;
    let request = |text| swage_core::CompletionRequest {
        model: None,
        messages: vec![ChatMessage::new(Role::User, text)],
        ..completion()
    };
    let blocked = provider
        .complete(request("other message"))
        .await
        .unwrap_err();
    assert!(
        matches!(blocked, ProviderError::CallStopped { sent: false, .. }),
        "{blocked}"
    );
    provider.complete(request("project update")).await.unwrap();
    state.model_checks.drained().await;
    assert_eq!(endpoint.asked(), 1);
    assert!(
        endpoint.asked.lock().unwrap()[0]
            .1
            .to_string()
            .contains("project update")
    );
    assert!(
        state
            .active_config()
            .models
            .default_model()
            .unwrap()
            .checked
            .api
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unsent_greeting_allows_the_message_when_the_connection_returns() {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let url = format!("http://{}/v1", socket.local_addr().unwrap());
    let gateway = Gateway::at(&url, "openai", json!({})).await;
    let state = &gateway.state;
    state.model_checks.start();
    let provider =
        crate::startup::conversation_completion_provider(state, &state.active_config()).await;
    state.model_checks.drained().await;
    assert!(gateway.row().await.checked.api.is_none());

    let listener = socket.listen(8).unwrap();
    let app = axum::Router::new()
        .fallback(|| async { whole(OpenAiApi::ChatCompletions, "reconnected", &[], None, None) });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let reply = provider.complete(completion()).await.unwrap();
    assert_eq!(reply.content, "reconnected");
}

/// A check of another model on this account can show that the account
/// works again. The run keeps its earlier failures through replay.
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_workflow_recovers_after_a_model_check_answers() {
    use crate::error::{Json, Path};
    use crate::test_support::observe_until;
    use crate::workflow::{post_run_event, start_inline_run};
    use axum::extract::State;
    use swage_protocol::client::workflow::{
        PostWorkflowRunEventRequest, StartInlineWorkflowRunRequest,
    };
    use swage_provider::live_work::LiveWork;
    use swage_storage::WorkflowStore;

    for (discover, recover) in [(false, false), (false, true), (true, true)] {
        let release = Arc::new(tokio::sync::Notify::new());
        let endpoint = running_with_routes(
            Endpoint {
                wait: Some(release.clone()),
                ..CARRIES
            },
            axum::Router::new().route(
                "/v1/models",
                axum::routing::get(|| async { axum::Json(json!({"data":[{"id":"chat"}]})) }),
            ),
        )
        .await;
        let gateway = Gateway::on(&endpoint, "openai", json!({})).await;
        const SOURCE: &str = "SWAGE_WORKFLOW_RECOVERY_KEY";
        let mut env = crate::test_support::ProcessEnvGuard::lock().await;
        env.set_var(SOURCE, "first");
        const OTHER: &str = "SWAGE_WORKFLOW_OTHER_KEY";
        env.set_var(OTHER, if recover { "first" } else { "another" });
        gateway.save(json!({
            "default_provider": "local",
            "providers": {
                "local": {"protocol":"openai", "base_url":endpoint.base_url, "api_key_env":SOURCE},
                "alias": {"protocol":"openai", "base_url":endpoint.base_url, "api_key_env":OTHER}
            },
            "default_model": KEY,
            "models": {
                KEY: {"provider_id":"local","model_id":"chat","aliases":[]},
                "alias:other": {"provider_id":"alias","model_id":"other","aliases":[]}
            },
            "generation_presets": {}
        })).await;
        let state = &gateway.state;
        let topic = gateway.storage.general_scope().await.unwrap();
        // A reply to an older request can arrive after the refusal.
        let original = state.active_provider();
        let provider = Arc::clone(&original);
        let older = tokio::spawn(async move { provider.complete(completion()).await });
        observe_until(async || (endpoint.asked() == 1).then_some(()))
            .await
            .unwrap();
        endpoint.now(Endpoint {
            fails: Some(401),
            ..CARRIES
        });
        if discover {
            state.model_checks.start();
        }
        let turn = LiveWork::default();
        let Json(run) = turn
            .clone()
            .within(start_inline_run(
                State(state.clone()),
                Path(topic.id),
                Json(StartInlineWorkflowRunRequest {
                    source: r#"
                    let failures = 0;
                    for (const task of ["first", "second"]) {
                        try { await agent(task); } catch { failures++; }
                    }
                    await awaitEvent({ kinds: ["operator.continue"] });
                    await agent("after recovery");
                    return failures;
                "#
                    .into(),
                    args: Value::Null,
                    budget: None,
                }),
            ))
            .await
            .unwrap();
        let wait = async |parked: bool| {
            observe_until(async || {
                let record = gateway
                    .storage
                    .get_workflow_run(run.id)
                    .await
                    .unwrap()
                    .unwrap();
                (matches!(record.state.as_str(), "completed" | "failed" | "cancelled")
                    || (parked && record.state == "parked"))
                    .then_some(record)
            })
            .await
            .unwrap()
        };
        let parked = wait(true).await;
        assert_eq!(parked.state, "parked", "{:?}", parked.error_message);
        state.model_checks.drained().await;
        assert_eq!(
            endpoint.asked(),
            2,
            "only the first worker may send the key"
        );
        release.notify_one();
        older.await.unwrap().unwrap();
        endpoint.now(CARRIES);
        crate::settings::discover_models(state, "local".into(), None, None)
            .await
            .unwrap();
        let check = check_model(state, "alias", "other", Vec::new())
            .await
            .unwrap();
        assert_eq!(check.failed, None);
        let before = endpoint.asked();
        assert!(before > 2);
        assert!(
            endpoint.sent_first_key.lock().unwrap()[2..]
                .iter()
                .all(|sent| *sent == recover)
        );
        let Json(_) = Box::pin(post_run_event(
            State(state.clone()),
            crate::config_change::RouteCaller::default(),
            Path(run.id),
            Json(PostWorkflowRunEventRequest {
                kind: "operator.continue".into(),
                payload: Value::Null,
            }),
        ))
        .await
        .unwrap();
        let finished = wait(false).await;
        state.model_checks.drained().await;
        // The original turn cannot use the resumed workflow's recovery.
        let blocked = turn.within(original.complete(completion())).await;
        assert!(
            matches!(
                blocked,
                Err(swage_core::ProviderError::KeyRefusedBefore { .. })
            ),
            "discovery={discover}, recovery={recover}: {blocked:?}"
        );
        if !recover {
            assert_eq!(
                endpoint.asked(),
                before,
                "an old reply, a listing and a different key cannot release the run"
            );
            assert_eq!(finished.state, "failed");
            continue;
        }
        assert_eq!(
            finished.final_output,
            Some(json!(2)),
            "discovery={discover}: {:?}",
            finished.error_message
        );
        let asked = endpoint.asked.lock().unwrap();
        let messages: Vec<_> = asked[before..]
            .iter()
            .filter(|(_, body)| body.to_string().contains("after recovery"))
            .collect();
        assert_eq!(messages.len(), 1);
    }
}
