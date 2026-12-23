//! What one sweep does: how many passes it begins, which model they run on,
//! which conversations it leaves alone, and how a failed pass is tried again.

use std::sync::{Arc, Mutex};

use swage_core::{CompletionRequest, FinishReason, Role, StreamChunk};
use swage_provider::LlmProvider;
use swage_storage::SqliteStorage;
use swage_storage::store::{AuditStore, SessionStore, Storage, TopicStore};

use super::tests::{attended_conversation, sweep};
use super::*;
use crate::test_support::CapturingMultiRoundProvider;

type Captured = Arc<Mutex<Vec<CompletionRequest>>>;

/// A gateway whose catalogue offers `earlier` and `current`, the second its
/// default, over a provider scripted round by round.
fn state_with(
    rounds: Vec<Vec<StreamChunk>>,
    root: &std::path::Path,
) -> (AppState, Arc<SqliteStorage>, Captured) {
    let mut config = swage_config::ResolvedConfig::default();
    config
        .providers
        .entries
        .insert("local".into(), Default::default());
    config.models.default = "current".into();
    for model in ["earlier", "current"] {
        config.models.entries.insert(
            model.into(),
            swage_config::ModelEndpointConfig {
                provider_id: "local".into(),
                model_id: model.into(),
                ..Default::default()
            },
        );
    }
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let (provider, captured) = CapturingMultiRoundProvider::new(rounds);
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all(Vec::new()),
        None,
        root.to_path_buf(),
    );
    (state, storage, captured)
}

fn replied() -> Vec<StreamChunk> {
    vec![
        StreamChunk::Delta {
            content: "Nothing here belonged in memory.".into(),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ]
}

fn failed() -> Vec<StreamChunk> {
    vec![StreamChunk::Error {
        message: "the model could not be loaded".into(),
    }]
}

fn models_asked(captured: &Captured) -> Vec<String> {
    let requests = captured.lock().unwrap();
    requests
        .iter()
        .map(|request| request.model.clone().unwrap_or_default())
        .collect()
}

/// A time by which a conversation spoken in just now has fallen quiet.
fn later() -> DateTime<Utc> {
    Utc::now() + Duration::minutes(11)
}

async fn sweep_at(state: &AppState, now: DateTime<Utc>) -> usize {
    curate_due_sessions(state, now, CancellationToken::new())
        .await
        .unwrap()
}

async fn retry_kept(storage: &SqliteStorage, attended: &Session) -> Option<CurationRetry> {
    metadata_retry(&storage.get_session(attended.id).await.unwrap().unwrap())
}

/// The curator session following `attended`, holding `model` as its own.
async fn curator_session_on(state: &AppState, attended: &Session, model: &str) -> Uuid {
    let curator = curator_session_for(state, &mut attended.clone())
        .await
        .unwrap();
    state
        .storage
        .set_session_selected_model(curator, Some(model.into()))
        .await
        .unwrap();
    curator
}

#[tokio::test(flavor = "multi_thread")]
async fn each_sweep_begins_a_few_passes_until_every_conversation_is_read() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, captured) = state_with((0..5).map(|_| replied()).collect(), root.path());
    for _ in 0..PASSES_PER_SWEEP + 2 {
        attended_conversation(&storage, &[(Role::User, "I live in Leeds.")]).await;
    }

    assert_eq!(sweep_at(&state, later()).await, PASSES_PER_SWEEP);
    assert_eq!(sweep_at(&state, later()).await, 2);
    assert_eq!(sweep_at(&state, later()).await, 0);
    assert_eq!(captured.lock().unwrap().len(), PASSES_PER_SWEEP + 2);
}

/// A failed pass has asked its model too, so it counts towards the few.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_pass_counts_towards_its_sweep() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, _) = state_with(
        (0..PASSES_PER_SWEEP + 2).map(|_| failed()).collect(),
        root.path(),
    );
    for _ in 0..PASSES_PER_SWEEP + 2 {
        attended_conversation(&storage, &[(Role::User, "I live in Leeds.")]).await;
    }

    assert_eq!(sweep_at(&state, later()).await, 0);

    let opened = storage
        .list_sessions_by_agent_id(MEMORY_CURATOR_AGENT_ID)
        .await
        .unwrap();
    assert_eq!(opened.len(), PASSES_PER_SWEEP);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pass_runs_on_the_configured_model_and_leaves_its_sessions_own() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, captured) = state_with(vec![replied(), replied()], root.path());
    let first_read_now = attended_conversation(&storage, &[(Role::User, "I keep bees.")]).await;
    let read_before = attended_conversation(&storage, &[(Role::User, "I live in Leeds.")]).await;
    let held = curator_session_on(&state, &read_before, "earlier").await;

    assert_eq!(sweep_at(&state, later()).await, 2);

    assert_eq!(models_asked(&captured), ["current", "current"]);
    let held = storage.get_session(held).await.unwrap().unwrap();
    assert_eq!(held.selected_model_id.as_deref(), Some("earlier"));
    let attended = storage
        .get_session(first_read_now.id)
        .await
        .unwrap()
        .unwrap();
    let opened = metadata_curator_session(&attended).expect("its curator session");
    let opened = storage.get_session(opened).await.unwrap().unwrap();
    assert_eq!(
        opened.selected_model_id, None,
        "a pass gives its session no model to keep"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pass_runs_though_its_session_holds_a_model_no_longer_offered() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, captured) = state_with(vec![replied()], root.path());
    let attended = attended_conversation(&storage, &[(Role::User, "I live in Leeds.")]).await;
    curator_session_on(&state, &attended, "removed-since").await;

    assert_eq!(sweep_at(&state, later()).await, 1);

    assert_eq!(models_asked(&captured), ["current"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_archived_conversation_is_read_once_it_is_back() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, captured) = state_with(vec![replied()], root.path());
    let attended = attended_conversation(&storage, &[(Role::User, "I live in Leeds.")]).await;
    let listed = sessions_due_for_curation(&state, later()).await.unwrap();
    assert_eq!(listed.len(), 1);
    storage
        .archive_inactive_sessions(later(), &[])
        .await
        .unwrap();

    assert_eq!(sweep_at(&state, later()).await, 0);
    assert_eq!(
        curate_sessions(&state, listed, sweep()).await,
        0,
        "archived after the sweep listed it"
    );
    assert!(captured.lock().unwrap().is_empty());

    storage.unarchive_session(attended.id).await.unwrap();
    assert_eq!(sweep_at(&state, later()).await, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_pass_waits_longer_before_each_further_try() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, captured) = state_with(vec![failed(), failed(), replied()], root.path());
    let attended = attended_conversation(&storage, &[(Role::User, "I live in Leeds.")]).await;
    let mut now = later();
    for failures in 1..=2 {
        let began = Utc::now();
        assert_eq!(sweep_at(&state, now).await, 0);
        let kept = retry_kept(&storage, &attended).await.expect("a wait");
        assert_eq!(kept.failures, failures);
        assert!(kept.not_before >= began + retry_wait(failures));
        let asked = captured.lock().unwrap().len();
        assert_eq!(
            sweep_at(&state, kept.not_before - Duration::seconds(1)).await,
            0
        );
        assert_eq!(
            captured.lock().unwrap().len(),
            asked,
            "nothing is asked before the wait is over"
        );
        now = kept.not_before.max(later());
    }

    assert_eq!(sweep_at(&state, now).await, 1);
    assert_eq!(retry_kept(&storage, &attended).await, None);
    let curated = storage
        .list_audit_events_by_session(attended.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.event_kind == "memory_curated")
        .count();
    assert_eq!(curated, 1);
}

#[test]
fn the_wait_doubles_with_each_failure_up_to_its_longest() {
    let minutes: Vec<i64> = [1, 2, 3, 7, 8, u32::MAX]
        .into_iter()
        .map(|failures| retry_wait(failures).num_minutes())
        .collect();
    assert_eq!(minutes, [5, 10, 20, 320, 360, 360]);
}

/// A pass that could not begin, or that the stopping gateway ended, says
/// nothing of whether the next would fail.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_kept_from_running_leaves_no_wait() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, captured) = state_with(Vec::new(), root.path());
    let attended = attended_conversation(&storage, &[(Role::User, "I live in Leeds.")]).await;
    let stopping = CancellationToken::new();
    stopping.cancel();
    assert_eq!(
        curate_due_sessions(&state, later(), stopping)
            .await
            .unwrap(),
        0
    );
    let curator = curator_session_on(&state, &attended, "earlier").await;
    state
        .occupy_session(curator, CancellationToken::new())
        .await;
    assert_eq!(sweep_at(&state, later()).await, 0);

    assert!(captured.lock().unwrap().is_empty());
    assert_eq!(retry_kept(&storage, &attended).await, None);
}
