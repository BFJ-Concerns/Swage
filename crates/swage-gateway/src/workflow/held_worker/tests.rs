use std::sync::Arc;

use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::{
    PostWorkflowRunEventRequest, StartInlineWorkflowRunRequest,
};
use swage_storage::{
    NewWorkflowRun, SessionStore, SqliteStorage, Storage, TopicStore, WorkflowJournalRecord,
    WorkflowRunRecord, WorkflowStore,
};
use swage_workflow::HeldWorkerOpen;
use uuid::Uuid;

use super::held_worker_replay_matches;

use crate::error::{Json, Path};
use crate::state::AppState;
use crate::test_support::NamedTool;
use crate::workflow::budget::TERMINAL_BUDGET_SEQUENCE;
use crate::workflow::engine_supervision::launch_existing_run;
use crate::workflow::journal::is_positional_journal_entry;
use crate::workflow::resumption::resume_run;
use crate::workflow::run_event::post_run_event;
use crate::workflow::start::{source_hash, start_inline_run};
use crate::workflow::test_support::{
    ScriptedRecordingProvider, fallback_test_state, scripted_text_output, wait_for_run_state,
    wait_for_terminal,
};

/// A run whose script is `source`, with a bounded lead and a provider
/// serving `outputs` in order. Returns the storage, the run, and the
/// provider so a test can read the journal and the provider's own view.
async fn run_held_worker_script(
    source: &str,
    outputs: Vec<Vec<swage_core::StreamChunk>>,
) -> (
    Arc<SqliteStorage>,
    WorkflowRunRecord,
    Arc<ScriptedRecordingProvider>,
    crate::test_support::SwageHomeGuard,
) {
    run_held_worker_script_with_config(source, outputs, swage_config::ResolvedConfig::default())
        .await
}

/// As `run_held_worker_script`, with every provider turn taking `delay`.
async fn run_held_worker_script_with_slow_turns(
    source: &str,
    outputs: Vec<Vec<swage_core::StreamChunk>>,
    config: swage_config::ResolvedConfig,
    delay: std::time::Duration,
) -> (
    Arc<SqliteStorage>,
    WorkflowRunRecord,
    Arc<ScriptedRecordingProvider>,
    crate::test_support::SwageHomeGuard,
) {
    run_held_worker_run(source, outputs, config, Some(delay)).await
}

/// A provider whose every turn takes `delay` to answer, so a test can tell
/// a reading taken when a turn started from one taken when it settled.
struct SlowScriptedProvider {
    inner: Arc<ScriptedRecordingProvider>,
    delay: std::time::Duration,
}

#[async_trait::async_trait]
impl swage_provider::LlmProvider for SlowScriptedProvider {
    fn model_id(&self) -> &str {
        self.inner.model_id()
    }

    async fn complete(
        &self,
        request: swage_core::CompletionRequest,
    ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
        self.inner.complete(request).await
    }

    async fn complete_with_tools(
        &self,
        request: swage_core::ToolCompletionRequest,
    ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
        self.inner.complete_with_tools(request).await
    }

    fn stream(
        &self,
        request: swage_core::CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>> {
        let inner = self.inner.stream(request);
        let delay = self.delay;
        Box::pin(futures::StreamExt::flatten(futures::stream::once(
            async move {
                tokio::time::sleep(delay).await;
                inner
            },
        )))
    }
}

/// As `run_held_worker_script`, with the runtime configuration the run
/// starts against — a catalogue the worker's model resolves through.
async fn run_held_worker_script_with_config(
    source: &str,
    outputs: Vec<Vec<swage_core::StreamChunk>>,
    config: swage_config::ResolvedConfig,
) -> (
    Arc<SqliteStorage>,
    WorkflowRunRecord,
    Arc<ScriptedRecordingProvider>,
    crate::test_support::SwageHomeGuard,
) {
    run_held_worker_run(source, outputs, config, None).await
}

async fn run_held_worker_run(
    source: &str,
    outputs: Vec<Vec<swage_core::StreamChunk>>,
    config: swage_config::ResolvedConfig,
    delay: Option<std::time::Duration>,
) -> (
    Arc<SqliteStorage>,
    WorkflowRunRecord,
    Arc<ScriptedRecordingProvider>,
    crate::test_support::SwageHomeGuard,
) {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let swage_home = crate::test_support::SwageHomeGuard::new();
    for agent in ["lead", "worker"] {
        crate::test_support::register_test_agent(storage.as_ref(), agent).await;
        let agent_dir = swage_home.path().join("general/agents").join(agent);
        std::fs::create_dir_all(&agent_dir).expect("create agent config directory");
        std::fs::write(
            agent_dir.join("config.toml"),
            "[tools]\nallow = [\"knowledge_search\"]\ndeny = []\nbundles = {}\n",
        )
        .expect("write agent config");
    }
    // The context a header or an opening may name for its workers.
    for (path, content) in [
        ("elements/owner.md", "The owner is {{owner}}."),
        ("elements/aside.md", "Left out of the briefing."),
        (
            "assemblies/focused.js",
            "add([{role: 'system', text: 'focused-assembly-42'}]); for (const element of elements) add(typeof element.render === 'function' ? element.render() : element);",
        ),
    ] {
        let path = swage_home.path().join(path);
        std::fs::create_dir_all(path.parent().expect("a directory")).expect("create it");
        std::fs::write(path, content).expect("write a piece of context");
    }
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            dispatch_bound_agent_ids: vec!["lead".into()],
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from(outputs)),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        match delay {
            Some(delay) => Arc::new(SlowScriptedProvider {
                inner: Arc::clone(&provider),
                delay,
            }) as Arc<dyn swage_provider::LlmProvider>,
            None => Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        },
        config,
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(NamedTool::new("knowledge_search")) as Arc<dyn crate::tool::Tool>
        ]),
        None,
        swage_home.path().to_path_buf(),
    );
    launch_existing_run(state.clone(), run.clone(), source.into(), None)
        .await
        .expect("launch held-worker run");
    wait_for_terminal(&state, run.id).await;
    let finished = storage
        .get_workflow_run(run.id)
        .await
        .expect("run query")
        .expect("finished run");
    (storage, finished, provider, swage_home)
}

fn worker_journal_actions(journal: &[WorkflowJournalRecord]) -> Vec<(String, String)> {
    journal
        .iter()
        .filter(|entry| entry.kind == "worker")
        .map(|entry| {
            (
                entry
                    .request
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                entry.status.clone(),
            )
        })
        .collect()
}

#[test]
fn held_worker_replay_accepts_the_same_model_aliases_as_opening() {
    let mut config = swage_config::ResolvedConfig::default();
    config.models.entries.insert(
        "steady".into(),
        swage_config::ModelEndpointConfig {
            aliases: vec!["steady-alias".into()],
            ..Default::default()
        },
    );
    config.models.entries.insert(
        "backup".into(),
        swage_config::ModelEndpointConfig {
            aliases: vec!["backup-alias".into()],
            ..Default::default()
        },
    );
    let requested = HeldWorkerOpen {
        model: Some("steady-alias".into()),
        fallback_model: Some("backup-alias".into()),
        ..HeldWorkerOpen::default()
    };
    let recorded = HeldWorkerOpen {
        model: Some("steady".into()),
        fallback_model: Some("backup".into()),
        ..HeldWorkerOpen::default()
    };

    let catalogues = super::HeldWorkerCatalogues {
        model: config.clone(),
        fallback: Some(config),
    };
    assert!(held_worker_replay_matches(
        &catalogues,
        &requested,
        &recorded
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_held_worker_carries_its_first_turn_into_its_second_and_records_its_life() {
    let source = r#"
        const worker = await session({agent: "default", label: "reviewer"});
        await send(worker, "restate the brief");
        const reading = await staleness(worker);
        const second = await send(worker, "now do the work");
        await close(worker);
        return {second, reading};
    "#;
    let (storage, run, provider, _home) = run_held_worker_script_with_config(
        source,
        vec![
            scripted_text_output("restated: gather the sources"),
            scripted_text_output("the work is done"),
        ],
        swage_config::ResolvedConfig {
            default_agent: Some("worker".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    let output = run.final_output.as_ref().expect("held-worker output");
    assert_eq!(output["second"], "the work is done");
    assert_eq!(output["reading"]["stale"], Value::Null);
    assert_eq!(output["reading"]["thresholdMs"], Value::Null);

    {
        let requests = provider.requests.lock().expect("requests");
        assert_eq!(requests.len(), 2, "two turns reached the provider");
        let second_turn = requests[1]
            .messages
            .iter()
            .map(swage_core::ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            second_turn.contains("restate the brief")
                && second_turn.contains("restated: gather the sources"),
            "the second turn carries the first turn's exchange: {second_turn}"
        );
    }

    let journal = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    assert_eq!(
        worker_journal_actions(&journal),
        vec![
            ("open".to_string(), "completed".to_string()),
            ("staleness".to_string(), "completed".to_string()),
            ("close".to_string(), "completed".to_string()),
        ],
        "creation, the staleness reading, and closure are all recorded facts"
    );
    assert_eq!(
        journal
            .iter()
            .filter(|entry| entry.kind == "agent_call" && entry.status == "completed")
            .count(),
        2,
        "each held turn is an ordinary journalled agent call"
    );
    let closure = journal
        .iter()
        .find(|entry| {
            entry.kind == "worker"
                && entry.request.get("action").and_then(Value::as_str) == Some("close")
        })
        .expect("closure entry");
    assert_eq!(closure.result.as_ref().unwrap()["closed_by"], "script");

    let opened = journal
        .iter()
        .find(|entry| {
            entry.kind == "worker"
                && entry.request.get("action").and_then(Value::as_str) == Some("open")
        })
        .expect("open entry");
    assert_eq!(opened.request["open"]["agent"], "default");
    assert_eq!(
        opened.result.as_ref().unwrap()["creation"]["agent"],
        "worker"
    );
    let worker_id = opened.result.as_ref().unwrap()["worker_id"]
        .as_str()
        .expect("worker id");
    assert!(
        journal
            .iter()
            .filter(|entry| entry.kind == "agent_call")
            .all(|entry| entry.request["worker"] == worker_id),
        "every turn names the worker it belongs to"
    );

    let original_output = run.final_output.clone();
    let original_worker_id = opened.id;
    let original_session_id = journal
        .iter()
        .find(|entry| entry.kind == "agent_call")
        .and_then(|entry| entry.result.as_ref())
        .and_then(|result| result["session_id"].as_str())
        .map(str::to_owned)
        .expect("recorded worker session");
    let original_staleness = journal
        .iter()
        .find(|entry| {
            entry.kind == "worker"
                && entry.request.get("action").and_then(Value::as_str) == Some("staleness")
        })
        .and_then(|entry| entry.result.clone())
        .expect("recorded staleness");
    storage
        .update_workflow_run_state(run.id, "interrupted", None, None, None)
        .await
        .expect("simulate process interruption");
    let replay_state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(NamedTool::new("knowledge_search")) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    );
    let _resumed = resume_run(State(replay_state.clone()), Path(run.id))
        .await
        .expect("resume held-worker run");
    wait_for_terminal(&replay_state, run.id).await;
    let replayed = storage
        .get_workflow_run(run.id)
        .await
        .expect("run")
        .expect("replayed run");
    assert_eq!(
        replayed.state, "completed",
        "replay error: {:?}",
        replayed.error_message
    );
    assert_eq!(replayed.final_output, original_output);
    assert_eq!(provider.requests.lock().expect("requests").len(), 2);
    let replay_journal = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    let replay_open = replay_journal
        .iter()
        .find(|entry| {
            entry.kind == "worker"
                && entry.request.get("action").and_then(Value::as_str) == Some("open")
        })
        .expect("replayed open");
    assert_eq!(replay_open.id, original_worker_id);
    assert_eq!(
        replay_journal
            .iter()
            .find(|entry| entry.kind == "agent_call")
            .and_then(|entry| entry.result.as_ref())
            .and_then(|result| result["session_id"].as_str()),
        Some(original_session_id.as_str()),
    );
    assert_eq!(
        replay_journal
            .iter()
            .find(|entry| {
                entry.kind == "worker"
                    && entry.request.get("action").and_then(Value::as_str) == Some("staleness")
            })
            .and_then(|entry| entry.result.as_ref()),
        Some(&original_staleness),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_throws_closes_the_worker_it_still_holds() {
    let source = r#"
        const worker = await session({agent: "worker"});
        await send(worker, "start something");
        throw new Error("the script gave up");
    "#;
    let (storage, run, _provider, _home) =
        run_held_worker_script(source, vec![scripted_text_output("started")]).await;
    assert_eq!(run.state, "failed");

    let journal = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    let closure = journal
        .iter()
        .find(|entry| {
            entry.kind == "worker"
                && entry.request.get("action").and_then(Value::as_str) == Some("close")
        })
        .expect("a run that throws still closes its held worker");
    assert_eq!(closure.status, "completed");
    assert_eq!(closure.result.as_ref().unwrap()["closed_by"], "run_end");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_end_closure_is_journalled_between_the_last_turn_and_the_terminal_record() {
    let source = r#"
        const worker = await session({agent: "worker"});
        await send(worker, "start something");
        throw new Error("the script gave up");
    "#;
    let (storage, run, _provider, _home) =
        run_held_worker_script(source, vec![scripted_text_output("started")]).await;
    assert_eq!(run.state, "failed");

    let journal = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    assert!(
        journal
            .iter()
            .filter(|entry| is_positional_journal_entry(entry))
            .all(|entry| entry.seq < TERMINAL_BUDGET_SEQUENCE),
        "no script entry is numbered past the reserved terminal record: {:?}",
        journal.iter().map(|entry| entry.seq).collect::<Vec<_>>()
    );
    let ordered = journal
        .iter()
        .map(|entry| {
            (
                entry.kind.as_str(),
                entry
                    .request
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        ordered,
        vec![
            ("worker", "open"),
            ("agent_call", ""),
            ("worker", "close"),
            ("terminal_budget", ""),
        ],
        "the journal reads in the order the run lived it"
    );
}

/// A catalogue with one configured default route, so a worker opened
/// without naming a model has something to be pinned to.
fn held_worker_route_config(threshold_ms: Option<u64>) -> swage_config::ResolvedConfig {
    let mut config = swage_config::ResolvedConfig::default();
    config.providers.default = "local".to_string();
    config.providers.entries.insert(
        "local".to_string(),
        swage_config::ProviderEndpointConfig {
            adapter: None,
            display_name: None,
            worker_staleness_threshold_ms: threshold_ms,
            protocol: swage_config::Protocol::OpenAi,
            base_url: Some("http://127.0.0.1:65535/v1".to_string()),
            api_key_secret_ref: None,
            api_key_env: None,
            command: None,
            state_dir: None,
            program_setup: false,
            plaintext_credentials: Default::default(),
            api: None,
        },
    );
    config.models.default = "steady".to_string();
    config.models.entries.insert(
        "steady".to_string(),
        swage_config::ModelEndpointConfig {
            provider_id: "local".to_string(),
            model_id: "steady-wire".to_string(),
            aliases: vec![],
            context_window: Some(4096),
            generation_preset: None,
            default_effort: Some(swage_protocol::client::settings::Effort::Low),
            capabilities: swage_config::ModelCapabilitiesConfig {
                instruction_layout: Default::default(),
                reasoning_replay: None,
                effort: Some(swage_core::EffortCapability::Levels {
                    levels: vec![swage_core::Effort::Low, swage_core::Effort::High],
                    can_disable: false,
                }),
                output_limit: None,
                accepts_supplied_reasoning: None,
                drops_earlier_reasoning: None,
                reads_images: None,
                effort_parameters: None,
                supports_tools: None,
                several_tool_calls: None,
                short_replies: None,
                effort_change_costs_cache: None,
            },
            listed: Default::default(),
            checked: Default::default(),
            missing_from_listing: false,
            offered: true,
            from_listing: false,
            served_api: None,
        },
    );
    config
}

/// A route whose default effort only its provider's listing declares pins
/// that effort when the worker opens, as one the model sets itself does.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_pins_the_listed_default_effort_when_it_opens() {
    let source = r#"
        const worker = await session({agent: "gateway"});
        await send(worker, "first");
        await close(worker);
        return worker.creation;
    "#;
    let mut config = held_worker_route_config(None);
    let route = config.models.entries.get_mut("steady").expect("route");
    route.default_effort = None;
    route.listed.default_effort = Some(swage_core::Effort::Low);
    crate::test_support::serve_listed_values_set_on_rows(&mut config);
    let (_storage, run, _provider, _home) = run_held_worker_script_with_config(
        source,
        vec![scripted_text_output("first done")],
        config,
    )
    .await;
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    let creation = run.final_output.as_ref().expect("creation envelope");
    assert_eq!(creation["effort"], "low");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_opened_without_a_model_is_pinned_to_the_route_it_opened_against() {
    let source = r#"
        const worker = await session({agent: "gateway"});
        await send(worker, "first");
        await send(worker, "second");
        await close(worker);
        return worker.creation;
    "#;
    let (storage, run, provider, _home) = run_held_worker_script_with_config(
        source,
        vec![
            scripted_text_output("first done"),
            scripted_text_output("second done"),
        ],
        held_worker_route_config(None),
    )
    .await;
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    let creation = run.final_output.as_ref().expect("creation envelope");
    assert_eq!(
        creation["model"], "steady",
        "an omitted model is resolved and pinned when the worker opens"
    );
    assert_eq!(
        creation["effort"], "low",
        "the route's default effort is fixed at creation too"
    );

    let journal = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    let opened = journal
        .iter()
        .find(|entry| {
            entry.kind == "worker"
                && entry.request.get("action").and_then(Value::as_str) == Some("open")
        })
        .expect("open entry");
    assert_eq!(
        opened.request["open"]["model"], "steady",
        "the recorded creation names the model the worker is held on"
    );

    let session_id = journal
        .iter()
        .find(|entry| entry.kind == "agent_call")
        .and_then(|entry| entry.result.as_ref())
        .and_then(|result| result["session_id"].as_str())
        .and_then(|id| Uuid::parse_str(id).ok())
        .expect("worker session id");
    assert_eq!(
        storage
            .get_session(session_id)
            .await
            .expect("session")
            .expect("worker session")
            .selected_model_id
            .as_deref(),
        Some("steady"),
        "the worker's own session persists the model it was opened on, so a \
         later change of the configured default cannot move its next turn"
    );
    assert_eq!(
        provider
            .requests
            .lock()
            .expect("requests")
            .iter()
            .map(|request| request.model.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("steady-wire"), Some("steady-wire")],
        "every turn runs on the pinned route"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_direct_call_on_a_worker_session_cannot_change_what_the_worker_was_opened_with() {
    let source = r#"
        const worker = await session({agent: "worker", tools: ["knowledge_search"]});
        await send(worker, "first");
        const refusals = {};
        try {
            await agent("harder", {
                agent: "worker",
                session: worker.session,
                tools: ["knowledge_search"],
                effort: "high",
            });
        } catch (error) { refusals.effort = error.message; }
        try {
            await agent("elsewhere", {
                agent: "worker",
                worker: worker.workerId,
                tools: [],
            });
        } catch (error) { refusals.tools = error.message; }
        try {
            await agent("otherwise briefed", {
                agent: "worker",
                session: worker.session,
                tools: ["knowledge_search"],
                elements: ["aside"],
            });
        } catch (error) { refusals.elements = `${error.name}: ${error.message}`; }
        await close(worker);
        return refusals;
    "#;
    let (_storage, run, provider, _home) = run_held_worker_script_with_config(
        source,
        vec![scripted_text_output("first done")],
        held_worker_route_config(None),
    )
    .await;
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    let refusals = run.final_output.as_ref().expect("refusals");
    for field in ["effort", "tools", "elements"] {
        let refusal = refusals[field].as_str().unwrap_or_default();
        assert!(
            refusal.contains("HeldWorkerError") && refusal.contains(field),
            "a direct call carrying only the worker's token still meets the \
             worker's creation bounds ({field}): {refusal}"
        );
    }
    assert_eq!(
        provider.requests.lock().expect("requests").len(),
        1,
        "neither escape reaches the provider"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn worker_staleness_counts_idle_time_from_the_turn_that_settled() {
    let turn_duration = std::time::Duration::from_millis(700);
    let source = r#"
        const worker = await session({agent: "gateway"});
        await send(worker, "take your time");
        const reading = await staleness(worker);
        await close(worker);
        return reading;
    "#;
    let (_storage, run, _provider, _home) = run_held_worker_script_with_slow_turns(
        source,
        vec![scripted_text_output("done at last")],
        held_worker_route_config(Some(600_000)),
        turn_duration,
    )
    .await;
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    let reading = run.final_output.as_ref().expect("staleness reading");
    assert_eq!(reading["thresholdMs"], 600_000);
    assert_eq!(reading["stale"], false);
    let idle_ms = reading["idleMs"].as_u64().expect("idle reading");
    assert!(
        idle_ms < turn_duration.as_millis() as u64 / 2,
        "idle time is the gap since the last turn settled, not the time \
         that turn spent working ({idle_ms}ms after a {}ms turn)",
        turn_duration.as_millis()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn worker_staleness_uses_the_hot_applied_route_threshold() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    crate::test_support::register_test_agent(storage.as_ref(), "worker").await;
    let swage_home = crate::test_support::SwageHomeGuard::new();
    let worker_dir = swage_home.path().join("general/agents/worker");
    std::fs::create_dir_all(&worker_dir).expect("create worker config directory");
    std::fs::write(worker_dir.join("config.toml"), "").expect("write worker config");
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        held_worker_route_config(None),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        swage_home.path().to_path_buf(),
    );
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                const worker = await session({agent: "worker"});
                await wait({timerMs: 1_000});
                const reading = await staleness(worker);
                await close(worker);
                return reading;
            "#
            .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start workflow");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if storage
                .list_workflow_journal(started.id)
                .await
                .expect("journal")
                .iter()
                .any(|entry| {
                    entry.kind == "worker"
                        && entry.request.get("action").and_then(Value::as_str) == Some("open")
                })
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("worker opens");
    state.replace_runtime(
        held_worker_route_config(Some(600_000)),
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
    );
    wait_for_terminal(&state, started.id).await;
    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    assert_eq!(
        run.final_output.as_ref().expect("staleness reading")["thresholdMs"],
        600_000,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_held_worker_turn_cannot_escalate_its_model_even_by_its_own_session_token() {
    let source = r#"
        const worker = await session({agent: "worker"});
        await send(worker, "first");
        let refusal = null;
        try {
            await agent("escalate", {
                agent: "worker",
                session: worker.session,
                model: "strong",
            });
        } catch (error) { refusal = error.message; }
        await close(worker);
        return refusal;
    "#;
    let (storage, run, provider, _home) =
        run_held_worker_script(source, vec![scripted_text_output("first done")]).await;
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    let refusal = run
        .final_output
        .as_ref()
        .and_then(Value::as_str)
        .expect("refusal message");
    assert!(
        refusal.contains("HeldWorkerError") && refusal.contains("model"),
        "escalation is refused by the host, not merely by the script surface: {refusal}"
    );
    assert_eq!(
        provider.requests.lock().expect("requests").len(),
        1,
        "the escalating turn never reaches the provider"
    );
    let journal = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    assert_eq!(
        journal
            .iter()
            .filter(|entry| entry.kind == "agent_call" && entry.status == "completed")
            .count(),
        1,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn held_worker_resolves_and_persists_the_fallback_model_for_continuation() {
    let (state, storage, provider, topic_id) = fallback_test_state(vec![
        vec![swage_core::StreamChunk::Error {
            message: "pinned refused".into(),
        }],
        scripted_text_output("created by fallback"),
        scripted_text_output("continued by fallback"),
    ])
    .await;
    let source = r#"
        const worker = await session({
            agent: "gateway", model: "pinned", fallbackModel: "fallback"
        });
        await send(worker, "create");
        const result = await send(worker, "continue");
        const reading = await staleness(worker);
        await close(worker);
        return {result, creation: worker.creation, reading};
    "#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start workflow");
    wait_for_terminal(&state, started.id).await;
    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    assert_eq!(
        run.final_output.as_ref().expect("worker output")["reading"]["thresholdMs"],
        222,
        "staleness follows the fallback route that now serves the worker"
    );

    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    let calls = journal
        .iter()
        .filter(|entry| entry.kind == "agent_call")
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 2);
    let open = journal
        .iter()
        .find(|entry| {
            entry.kind == "worker"
                && entry.request.get("action").and_then(Value::as_str) == Some("open")
        })
        .expect("worker open");
    assert_eq!(
        open.result.as_ref().expect("open result")["creation"]["fallback_model"],
        "fallback",
        "the resolved fallback is part of the worker's recorded creation envelope"
    );
    assert!(calls.iter().all(|entry| {
        entry
            .result
            .as_ref()
            .and_then(|result| result["served_model"].as_str())
            == Some("fallback")
    }));
    let session_id = calls[0]
        .result
        .as_ref()
        .and_then(|result| result["session_id"].as_str())
        .and_then(|id| Uuid::parse_str(id).ok())
        .expect("worker session id");
    assert_eq!(
        storage
            .get_session(session_id)
            .await
            .expect("session")
            .expect("worker session")
            .selected_model_id
            .as_deref(),
        Some("fallback")
    );
    assert_eq!(
        provider
            .requests
            .lock()
            .expect("requests")
            .iter()
            .map(|request| request.model.as_deref())
            .collect::<Vec<_>>(),
        vec![
            Some("pinned-wire"),
            Some("fallback-wire"),
            Some("fallback-wire")
        ],
        "continuation must use the persisted fallback without retrying the failed primary"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caught_held_worker_refusal_preserves_journal_replay() {
    let (state, storage, _, topic_id) = fallback_test_state(vec![]).await;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                try {
                    await session({ agent: "memory-curator" });
                } catch (error) {
                    if (!error.message.includes("platform's own agent")) throw error;
                    const worker = await session({ agent: "gateway" });
                    await close(worker);
                    return "closed valid worker";
                }
                throw new Error("the named worker was admitted");
            "#
            .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start workflow");
    wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "completed", "{:?}", run.error_message);
    assert_eq!(
        run.final_output,
        Some(Value::String("closed valid worker".into()))
    );
    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");

    storage
        .update_workflow_run_state(started.id, "interrupted", None, None, None)
        .await
        .expect("simulate restart");
    resume_run(State(state.clone()), Path(started.id))
        .await
        .expect("resume workflow");
    wait_for_terminal(&state, started.id).await;

    let resumed = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(
        resumed.state,
        "completed",
        "resume failed: {:?}. Original journal positions: {:?}",
        resumed.error_message,
        journal
            .iter()
            .map(|entry| (&entry.kind, entry.seq))
            .collect::<Vec<_>>()
    );
    assert_eq!(resumed.final_output, run.final_output);
    let worker_positions = journal
        .iter()
        .filter(|entry| entry.kind == "worker")
        .map(|entry| (entry.seq, entry.request["action"].as_str()))
        .collect::<Vec<_>>();
    assert_eq!(worker_positions, [(0, Some("open")), (1, Some("close"))]);
}

/// What each request the provider was sent says of the owner, and whether
/// it carries the element left out.
fn briefings(provider: &ScriptedRecordingProvider) -> Vec<(bool, bool)> {
    provider
        .requests
        .lock()
        .expect("requests")
        .iter()
        .map(|request| {
            let text = request
                .messages
                .iter()
                .map(swage_core::ChatMessage::text_content)
                .collect::<Vec<_>>()
                .join("\n");
            (
                text.contains("The owner is Ada."),
                text.contains("Left out of the briefing."),
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_context_a_header_names_reaches_every_turn_of_a_held_worker() {
    let source = r#"
        export const defaults = {
            elements: ["owner"], variables: { owner: "Ada" }, assembly: "focused",
        };
        const worker = await session({ agent: "worker" });
        await send(worker, "first");
        const second = await send(worker, "second");
        await close(worker);
        return second;
    "#;
    let (_storage, run, provider, _home) = run_held_worker_script_with_config(
        source,
        vec![
            scripted_text_output("first done"),
            scripted_text_output("second done"),
        ],
        held_worker_route_config(None),
    )
    .await;
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    assert_eq!(run.final_output, Some(Value::from("second done")));
    assert_eq!(briefings(&provider), [(true, false), (true, false)]);
}

/// A run 0.3.0 left with a worker open and nothing yet sent to it goes on:
/// its opening is recorded as that release recorded one, whatever the header
/// names besides.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_the_release_opened_is_sent_its_turns_after_an_upgrade() {
    let (state, storage, _provider, topic_id) =
        fallback_test_state(vec![scripted_text_output("first done")]).await;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                export const defaults = { variables: { owner: "Ada" } };
                const worker = await session({ label: "reader" });
                await awaitEvent({ kinds: ["operator.continue"] });
                return await send(worker, "first");
            "#
            .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start workflow");
    wait_for_run_state(&storage, started.id, "parked").await;
    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    let opening = &journal[0].request;
    assert_eq!(opening["action"], "open");
    assert!(
        opening["open"].get("variables").is_none(),
        "0.3.0 recorded nothing of what a worker is briefed with: {opening}"
    );
    let _ = Box::pin(post_run_event(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(started.id),
        Json(PostWorkflowRunEventRequest {
            kind: "operator.continue".into(),
            payload: Value::Null,
        }),
    ))
    .await
    .expect("wake the run");
    wait_for_terminal(&state, started.id).await;
    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "completed", "{:?}", run.error_message);
    assert_eq!(run.final_output, Some(Value::from("first done")));
}

/// `null` at the opening makes a worker without what the header gives, and
/// it is then sent its turns as it was opened.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_opened_without_what_the_header_sets_can_be_sent_every_turn() {
    for (setting, value) in [
        ("agent", r#""worker""#),
        ("task", r#""no-such-task""#),
        ("tools", r#"["knowledge_search"]"#),
        ("skills", r#"["no-such-skill"]"#),
        ("fallbackModel", r#""steady""#),
        ("effort", r#""high""#),
        ("elements", r#"["aside"]"#),
        ("variables", r#"{ owner: "nobody" }"#),
        ("assembly", r#""focused""#),
    ] {
        let source = format!(
            r#"
            export const defaults = {{ {setting}: {value} }};
            const worker = await session({{ {setting}: null }});
            await send(worker, "first");
            return await send(worker, "second");
            "#
        );
        let (_storage, run, provider, _home) = run_held_worker_script_with_config(
            &source,
            vec![
                scripted_text_output("first done"),
                scripted_text_output("second done"),
            ],
            held_worker_route_config(None),
        )
        .await;
        assert_eq!(run.state, "completed", "{setting}: {:?}", run.error_message);
        assert_eq!(provider.requests.lock().expect("requests").len(), 2);
    }
}

/// A call that goes on with an earlier call's worker sends it what it
/// started with, whatever the header gives a new one.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_does_not_stop_a_call_that_continues_an_earlier_one() {
    for (header, opening) in [
        (r#"{ model: "steady" }"#, "{}"),
        (r#"{ agent: "worker", tools: ["knowledge_search"] }"#, "{}"),
        (
            r#"{ agent: "worker", tools: ["knowledge_search"], skills: ["no-such-skill"] }"#,
            "{ agent: null, tools: null, skills: null }",
        ),
        (r#"{ task: "no-such-task" }"#, "{ task: null }"),
        (r#"{ cwd: "/no/such/folder" }"#, "{ cwd: null }"),
    ] {
        let source = format!(
            r#"
            export const defaults = {header};
            const drafted = agentStart("draft", {opening});
            await drafted.result;
            const revised = agentStart("revise", {{ session: drafted.session }});
            await revised.result;
            return await agent("polish", {{ session: revised.session }});
            "#
        );
        let (_storage, run, _provider, _home) = run_held_worker_script_with_config(
            &source,
            vec![
                scripted_text_output("drafted"),
                scripted_text_output("revised"),
                scripted_text_output("polished"),
            ],
            held_worker_route_config(None),
        )
        .await;
        assert_eq!(run.state, "completed", "{header}: {:?}", run.error_message);
        assert_eq!(run.final_output, Some(Value::from("polished")), "{header}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_whose_call_failed_is_done() {
    let source = r#"
        const handle = agentStart("work", { agent: "no-such-agent" });
        const atOnce = handle.done;
        const wake = await wait({ watches: [handle] });
        return { atOnce, failed: wake.error !== undefined, done: handle.done };
    "#;
    let (_storage, run, _provider, _home) = run_held_worker_script(source, vec![]).await;
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    assert_eq!(
        run.final_output,
        Some(serde_json::json!({ "atOnce": false, "failed": true, "done": true }))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_owns_its_briefing_from_the_moment_the_script_asks_for_it() {
    let source = r#"
        const options = {elements: ["owner"], variables: {owner: "Ada"}, assembly: "focused"};
        const opening = session(options);
        options.variables.owner = "Grace";
        const w = await opening;
        options.elements.push("aside");
        w.creation.variables.owner = "Eve";
        w.creation.assembly = null;
        await send(w, "first");
        return w.creation.variables.owner;
    "#;
    let (_, run, provider, _home) = run_held_worker_script_with_config(
        source,
        vec![scripted_text_output("done")],
        held_worker_route_config(None),
    )
    .await;
    assert_eq!(run.state, "completed", "{:?}", run.error_message);
    assert_eq!(briefings(&provider), [(true, false)]);
    assert_eq!(run.final_output, Some(Value::from("Ada")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_direct_start_and_every_continuation_share_the_worker_and_its_assembly() {
    let source = r#"
        const w = await session({agent: "worker", elements: ["owner"],
            variables: {owner: "Ada", year: "1843"}, assembly: "focused"});
        const first = agentStart("first", {worker: w.workerId});
        await first.result;
        await agent("second", {session: first.session});
        await agent("third", {worker: w.workerId, variables: {year: "1843", owner: "Ada"}});
        await send(w, "fourth");
        return [w.turns, w.session.session_id === first.session.session_id];
    "#;
    let (_, run, provider, _home) = run_held_worker_script_with_config(
        source,
        vec![scripted_text_output("done"); 4],
        held_worker_route_config(None),
    )
    .await;
    assert_eq!(run.state, "completed", "{:?}", run.error_message);
    assert_eq!(run.final_output, Some(serde_json::json!([4, true])));
    assert_eq!(briefings(&provider), [(true, false); 4]);
    for request in provider.requests.lock().expect("requests").iter() {
        assert!(
            request
                .messages
                .iter()
                .any(|m| m.text_content().contains("focused-assembly-42"))
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_direct_turn_holds_the_worker_until_it_settles_and_close_ends_the_session() {
    let source = r#"
        const w = await session();
        await send(w, "first");
        const saved = w.session;
        const second = agentStart("second", {session: saved, effort: w.creation.effort});
        const busy = w.busy;
        let closeRefused = false;
        try { await close(w); } catch (error) { closeRefused = error.name === "HeldWorkerError"; }
        await second.result;
        await close(w);
        let closed = false;
        try { await agent("third", {session: saved, effort: w.creation.effort}); }
        catch (error) { closed = error.name === "HeldWorkerError"; }
        return [busy, closeRefused, closed, w.busy, w.closed];
    "#;
    let (_, run, provider, _home) = run_held_worker_script_with_config(
        source,
        vec![scripted_text_output("done"); 3],
        held_worker_route_config(None),
    )
    .await;
    assert_eq!(run.state, "completed", "{:?}", run.error_message);
    assert_eq!(
        run.final_output,
        Some(serde_json::json!([true, true, true, false, true]))
    );
    assert_eq!(provider.requests.lock().expect("requests").len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_direct_turn_compares_named_variables_and_keeps_element_order() {
    let source = r#"
        const options = {elements: ["owner", "aside"], variables: {owner: "Ada", year: "1843"}};
        const w = await session(options);
        await send(w, "first");
        const repeat = {...options, session: w.session};
        const refused = [];
        for (const change of [{elements: ["aside", "owner"]}, {variables: {owner: "Grace", year: "1843"}}, {assembly: "focused"}]) {
            try { await agent("changed", {...repeat, ...change}); }
            catch (error) { refused.push(error.name); }
        }
        await agent("same", {...repeat, variables: {year: "1843", owner: "Ada"}});
        return refused;
    "#;
    let (_, run, provider, _home) = run_held_worker_script_with_config(
        source,
        vec![scripted_text_output("done"); 2],
        held_worker_route_config(None),
    )
    .await;
    assert_eq!(run.state, "completed", "{:?}", run.error_message);
    assert_eq!(
        run.final_output,
        Some(serde_json::json!([
            "HeldWorkerError",
            "HeldWorkerError",
            "HeldWorkerError"
        ]))
    );
    assert_eq!(provider.requests.lock().expect("requests").len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_direct_turn_releases_the_worker_for_another_call() {
    let source = r#"
        const w = await session();
        const invalid = agentStart("invalid", {worker: w.workerId, schema: {type: 7}});
        try { await invalid.result; } catch (error) {
            if (error.name !== "InvalidAgentSchemaError") throw error;
        }
        const ready = invalid.done && !w.busy;
        const turn = agent("first", {worker: w.workerId});
        let refused;
        try { await send(w, "overlap"); } catch (error) { refused = error.name; }
        await turn;
        const closing = close(w);
        let late;
        try { await agent("late", {session: w.session}); } catch (error) { late = error.name; }
        await closing;
        return [ready, refused, late, w.turns, w.closed];
    "#;
    let (_, run, provider, _home) = run_held_worker_script_with_config(
        source,
        vec![scripted_text_output("done")],
        held_worker_route_config(None),
    )
    .await;
    assert_eq!(run.state, "completed", "{:?}", run.error_message);
    assert_eq!(
        run.final_output,
        Some(serde_json::json!([
            true,
            "HeldWorkerError",
            "HeldWorkerError",
            1,
            true
        ]))
    );
    assert_eq!(provider.requests.lock().expect("requests").len(), 1);
}

mod upgrade;
