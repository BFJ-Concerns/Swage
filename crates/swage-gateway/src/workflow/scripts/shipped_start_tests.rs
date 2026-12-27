//! Every shipped workflow starts on whatever models an installation has.

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::extract::State;
use serde_json::{Value, json};
use swage_config::{ModelEndpointConfig, Protocol, ProviderEndpointConfig, ResolvedConfig};
use swage_protocol::client::workflow::StartWorkflowRunRequest;
use swage_storage::{
    SqliteStorage, TopicStore, WorkflowRunModels, WorkflowRunRecord, WorkflowStore,
};
use uuid::Uuid;

use super::list_scripts;
use crate::config_change::RouteCaller;
use crate::error::{Json, Path};
use crate::state::AppState;
use crate::workflow::staffing::capture_models;
use crate::workflow::start::start_saved_run;
use crate::workflow::test_support::{
    CapturedBodies, ScriptedRecordingProvider, grant_workspace, scripted_text_output,
    served_models, wait_for_terminal, workflow_test_config,
};

const WORKFLOW_SKILLS: [&str; 5] = ["assembly", "commission", "maestro", "research", "shakedown"];

/// The least each shipped workflow asks for before it calls a worker, with
/// every directory under `root`. A workflow added to the shipped set is
/// added here.
fn arguments(workflow: &str, root: &str) -> Value {
    let unit = json!({
        "briefPath": "brief.md", "worktree": root, "commissionPath": "commission.md",
        "spinePath": "spine.md", "verificationPath": "verification.md", "unitDir": "unit",
        "mergePolicy": "direct-merge", "annexeConfigPath": "config.toml", "proofMode": "mutation",
    });
    match workflow {
        "build-verify" | "docs-update" | "estate-unit" => unit,
        "triage-wave" => json!({
            "repo": root, "commissionPath": "commission.md", "spinePath": "spine.md",
            "retiredPath": "retired.md", "ledgerPath": "ledger.md",
            "obligationsDir": "obligations", "tasksPath": "tasks.md",
            "outPath": "proposal.md", "waves": 1,
        }),
        "blind-rederivation" => json!({
            "run_dir": root, "domain": "notes", "chunks": [{"id": "one", "brief": "Keep notes."}],
        }),
        "commitment-audit" => json!({
            "transcripts": ["transcript.jsonl"],
            "commitments": [{"id": "C1", "text": "Notes are kept."}],
        }),
        "divergent-survey" => json!({
            "run_dir": root, "brief": {"outcome": "Notes are kept."}, "count": 2,
        }),
        "draft-review" => json!({"draft": "Notes are kept.", "lenses": ["consistency"]}),
        "grounding" => json!({
            "repo": root,
            "candidates": [
                {"id": "c1", "feature": "Notes are kept."},
                {"id": "c2", "feature": "Notes are found again."},
            ],
        }),
        "preservation" => json!({"baseline": "Notes are kept.", "candidate": "Notes are kept."}),
        "teardown-audit" => json!({
            "repo": root, "baseCommit": "0123456", "headCommit": "1234567",
            "obligationsDir": "obligations", "retiredPath": "/retired.md",
            "teardownsDir": "/teardowns", "reportPath": "/report.md", "sweeps": 1,
        }),
        "research-sweep" => json!({"subject": "notes", "purpose": "to keep them"}),
        "driver-wave" => json!({
            "charters": [{
                "id": "one", "workspace": root, "prompt": "Keep a note.", "timeoutMs": 60_000,
            }],
        }),
        "judgement-wave" => json!({
            "findingsRef": "severity vocabulary",
            "sessions": [{
                "id": "one", "evidenceDir": root, "charter": "Keep a note.",
                "riskTier": "high", "sampleSize": 1,
            }],
        }),
        other => panic!("no arguments for the shipped workflow {other:?}"),
    }
}

/// The requests an installation's models received, whether the provider
/// running in process or the endpoint behind the configured one served them.
struct Served {
    running: Arc<ScriptedRecordingProvider>,
    endpoint: CapturedBodies,
}

impl Served {
    /// The provider-facing ids of the models asked since the last call.
    fn take(&self) -> BTreeSet<String> {
        let mut models: BTreeSet<_> = served_models(&self.endpoint).into_iter().collect();
        self.endpoint.lock().expect("captured bodies").clear();
        models.extend(
            self.running
                .requests
                .lock()
                .expect("requests")
                .drain(..)
                .filter_map(|request| request.model),
        );
        models
    }
}

/// An installation offering `models`, the first of them its Default.
async fn installation(models: &[&str]) -> (AppState, Arc<SqliteStorage>, Served) {
    let (url, endpoint) =
        crate::test_support::spawn_answering_capture_endpoint("/v1/chat/completions").await;
    let mut config: ResolvedConfig = workflow_test_config();
    config.providers.entries.insert(
        "served".into(),
        ProviderEndpointConfig {
            protocol: Protocol::OpenAi,
            base_url: Some(url),
            ..Default::default()
        },
    );
    config.models.entries = models
        .iter()
        .map(|id| {
            (
                format!("served/{id}"),
                ModelEndpointConfig {
                    provider_id: "served".into(),
                    model_id: (*id).into(),
                    ..Default::default()
                },
            )
        })
        .collect();
    config.models.default = format!("served/{}", models[0]);
    let running = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(vec![scripted_text_output("done"); 500].into()),
        requests: std::sync::Mutex::default(),
    });
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        running.clone(),
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    state.skill_switches.switch_on_unrecorded(&WORKFLOW_SKILLS);
    (state, storage, Served { running, endpoint })
}

async fn run_to_its_end(
    state: &AppState,
    storage: &SqliteStorage,
    id: Uuid,
    args: Value,
) -> WorkflowRunRecord {
    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(id),
        Json(StartWorkflowRunRequest { args, budget: None }),
    )
    .await
    .unwrap_or_else(|error| panic!("the start was refused: {error}"));
    wait_for_terminal(state, started.id).await;
    storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present")
}

/// What each of the run's worker calls that failed said.
async fn worker_errors(storage: &SqliteStorage, run: Uuid) -> Vec<String> {
    storage
        .list_workflow_journal(run)
        .await
        .expect("journal")
        .into_iter()
        .filter_map(|entry| entry.error_message)
        .collect()
}

/// Start every shipped workflow on an installation offering `models`, naming
/// none, and check that each reaches its workers on the Default.
async fn every_shipped_workflow_runs_on_the_default_of(models: &[&str]) {
    let (state, storage, served) = installation(models).await;
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    let root = tempfile::tempdir().expect("workspace");
    grant_workspace(&storage, topic.id, root.path()).await;
    let Json(list) = list_scripts(State(state.clone()), RouteCaller::default(), Path(topic.id))
        .await
        .expect("workflow list");
    let shipped: usize = WORKFLOW_SKILLS
        .iter()
        .map(|skill| crate::shipped_skills::workflow_files(skill).count())
        .sum();
    assert_eq!(
        list.scripts.len(),
        shipped,
        "every shipped workflow is listed"
    );

    for script in list.scripts {
        let args = arguments(&script.name, &root.path().to_string_lossy());
        let run = run_to_its_end(&state, &storage, script.id, args).await;
        let name = &script.name;
        assert!(
            run.models.roles.values().all(Option::is_none),
            "{name}: a role nobody named a model for names none: {:?}",
            run.models.roles
        );
        assert_eq!(
            served.take(),
            [models[0].to_owned()].into(),
            "{name}: {:?}, workers: {:?}",
            run.error_message,
            worker_errors(&storage, run.id).await
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_shipped_workflow_starts_on_an_install_with_one_model() {
    every_shipped_workflow_runs_on_the_default_of(&["house-model"]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_shipped_workflow_starts_on_an_install_with_several_models() {
    every_shipped_workflow_runs_on_the_default_of(&["claude-opus-5-5", "gpt-6.1-sol", "other"])
        .await;
}

/// Both readers' models are asked, and neither gives a reply the review can
/// use: every worker here answers with one word. The review then reports
/// what came back, which is nothing from either, and makes no claim of a
/// second family on the strength of how it was set up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_runs_on_the_two_models_its_starter_names_and_claims_only_what_came_back() {
    let (state, storage, served) =
        installation(&["house-model", "claude-opus-5-5", "gpt-6.1-sol"]).await;
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    let mut args = arguments("draft-review", "");
    args["models"] = json!({"first": "served/gpt-6.1-sol", "second": "served/claude-opus-5-5"});

    let Json(list) = list_scripts(State(state.clone()), RouteCaller::default(), Path(topic.id))
        .await
        .expect("workflow list");
    let review = list
        .scripts
        .into_iter()
        .find(|script| script.name == "draft-review")
        .expect("shipped draft review");

    let run = run_to_its_end(&state, &storage, review.id, args).await;

    assert_eq!(
        served.take(),
        ["claude-opus-5-5".to_owned(), "gpt-6.1-sol".to_owned()].into()
    );
    assert_eq!(
        run.models.roles["first"].as_deref(),
        Some("served/gpt-6.1-sol")
    );
    assert_eq!(run.models.role_families["first"], "gpt");
    assert_eq!(run.models.role_families["second"], "claude");
    let output = run.final_output.expect("review output");
    assert_eq!(output["cross_family"], false, "{output}");
    for reader in ["first", "second"] {
        let read = &output["readers"][reader];
        assert_eq!(read["attacks"], 1, "{output}");
        assert_eq!(read["attacks_answered"], 0, "{output}");
        assert_eq!(read["answered"], 0, "{output}");
        assert_eq!(read["model"], Value::Null, "{output}");
        assert_eq!(read["family"], Value::Null, "{output}");
    }
}

/// The commitment audit marks its mining light and leaves its judgement on
/// the conversation's model.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_role_marked_light_takes_the_light_work_model_unless_one_is_named() {
    let (state, storage, _) = installation(&["house-model", "small"]).await;
    let topic = storage.general_scope().await.expect("topic");
    let mut config = state.active_config();
    config.models.light = "served/small".into();
    state.replace_runtime(
        config,
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
    );
    let source = crate::shipped_skills::workflow_files("commission")
        .find(|file| file.path.ends_with("/commitment-audit.js"))
        .expect("shipped commitment audit")
        .contents;
    let roles = async |args: Value| {
        capture_models(
            &state,
            topic.id,
            source,
            &args,
            WorkflowRunModels::default(),
        )
        .await
        .expect("roles")
        .roles
    };

    let unnamed = roles(json!({})).await;
    assert_eq!(unnamed["miner.first"].as_deref(), Some("served/small"));
    assert_eq!(unnamed["reader.first"], None);

    let named = roles(json!({"models": {"first": "served/house-model"}})).await;
    assert_eq!(named["miner.first"].as_deref(), Some("served/house-model"));
    assert_eq!(named["miner.second"].as_deref(), Some("served/small"));
}
