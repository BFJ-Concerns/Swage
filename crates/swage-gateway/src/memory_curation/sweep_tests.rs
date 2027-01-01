//! What one sweep does: how many passes it begins, which model they run on,
//! which conversations it leaves alone, and how a failed pass is tried again.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use swage_core::{CompletionRequest, FinishReason, Role, StreamChunk};
use swage_provider::LlmProvider;
use swage_storage::store::{
    AuditStore, MessageStore, SessionStore, Storage, ThreadStore, TopicStore, TurnStore,
};
use swage_storage::{ContextSnapshotStore, SqliteStorage};

use super::tests::{attended_conversation, attended_conversation_in, sweep};
use super::*;
use crate::test_support::CapturingMultiRoundProvider;

type Captured = Arc<Mutex<Vec<CompletionRequest>>>;

/// A gateway whose catalogue offers `earlier` and `current`, the second its
/// default, over a provider scripted round by round.
fn state_with(
    rounds: Vec<Vec<StreamChunk>>,
    root: &std::path::Path,
) -> (AppState, Arc<SqliteStorage>, Captured) {
    let (provider, captured) = CapturingMultiRoundProvider::new(rounds);
    let (state, storage) = state_over(Arc::new(provider), root);
    (state, storage, captured)
}

fn state_over(
    provider: Arc<dyn LlmProvider>,
    root: &std::path::Path,
) -> (AppState, Arc<SqliteStorage>) {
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
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        provider,
        config,
        crate::tool::ToolDispatcher::allow_all(Vec::new()),
        None,
        root.to_path_buf(),
    );
    (state, storage)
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

/// Make `model` the one `attended` runs on, as the person's choice does.
async fn choose_model(storage: &SqliteStorage, attended: &Session, model: &str) {
    storage
        .set_session_selected_model(attended.id, Some(model.into()))
        .await
        .unwrap();
}

async fn say_more(storage: &SqliteStorage, attended: &Session, said: &str) {
    let thread = resolve_thread_for_session(storage, attended.id, None)
        .await
        .unwrap();
    storage
        .append_message(swage_storage::fixtures::append_message(
            thread.id,
            Role::User,
            said,
        ))
        .await
        .unwrap();
}

/// A configuration file's lines that switch `model` off.
fn switched_off(model: &str) -> String {
    format!(
        "[models.entries.{model}]\nprovider_id = \"local\"\nmodel_id = \"{model}\"\noffered = false\n"
    )
}

/// Write the configuration file of `agent_id` in General.
fn write_agent_file(root: &std::path::Path, agent_id: &str, config: &str) {
    let directory = ScopeLocation::General.agent_dir(root, agent_id);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("config.toml"), config).unwrap();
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

/// A pass runs on the model its conversation's next turn would, read afresh
/// each time, not on the installation's default.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_follows_the_model_its_conversation_is_on_now() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, captured) = state_with(vec![replied(), replied()], root.path());
    let attended = attended_conversation(&storage, &[(Role::User, "I keep bees.")]).await;
    choose_model(&storage, &attended, "earlier").await;
    assert_eq!(sweep_at(&state, later()).await, 1);

    choose_model(&storage, &attended, "current").await;
    say_more(&storage, &attended, "I sold the bees.").await;
    assert_eq!(sweep_at(&state, later()).await, 1);

    assert_eq!(models_asked(&captured), ["earlier", "current"]);
    let attended = storage.get_session(attended.id).await.unwrap().unwrap();
    assert_eq!(attended.selected_model_id.as_deref(), Some("current"));
    let curator = metadata_curator_session(&attended).unwrap();
    let curator = storage.get_session(curator).await.unwrap().unwrap();
    assert_eq!(
        curator.selected_model_id, None,
        "following a conversation gives the curator's session no model to keep"
    );
}

/// A model the curator's agent file names is memory's own.
#[tokio::test(flavor = "multi_thread")]
async fn a_model_named_for_the_curator_serves_every_conversations_passes() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, captured) = state_with(vec![replied()], root.path());
    write_agent_file(
        root.path(),
        MEMORY_CURATOR_AGENT_ID,
        "[models]\ndefault = \"current\"\n",
    );
    let attended = attended_conversation(&storage, &[(Role::User, "I keep bees.")]).await;
    choose_model(&storage, &attended, "earlier").await;

    assert_eq!(sweep_at(&state, later()).await, 1);

    assert_eq!(models_asked(&captured), ["current"]);
}

/// A conversation with no choice of its own is on the model its agent's file
/// names, which may be one that file alone offers.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_follows_a_model_only_its_conversations_agent_offers() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, captured) = state_with(vec![replied()], root.path());
    let attended = attended_conversation(&storage, &[(Role::User, "I keep bees.")]).await;
    write_agent_file(
        root.path(),
        &attended.agent_id,
        "[models]\ndefault = \"private\"\n\
         [models.entries.private]\nprovider_id = \"local\"\nmodel_id = \"current\"\n",
    );

    assert_eq!(sweep_at(&state, later()).await, 1);

    assert_eq!(models_asked(&captured), ["current"]);
    let attended = storage.get_session(attended.id).await.unwrap().unwrap();
    let curator = metadata_curator_session(&attended).unwrap();
    let thread = resolve_thread_for_session(storage.as_ref(), curator, None)
        .await
        .unwrap();
    let turns = storage.list_turns_by_thread(thread.id).await.unwrap();
    let context = storage.get_snapshot(turns[0].id).await.unwrap().unwrap();
    let context: serde_json::Value = serde_json::from_str(&context).unwrap();
    assert_eq!(
        context["provider_visible"]["effective_model"]["catalogue_entry"],
        "private"
    );
}

/// Where the conversation's own turn would be refused for its model, so is
/// the pass, which then waits as any failed pass does. Nothing said in the
/// conversation goes to another model instead.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_goes_to_no_other_model_where_its_conversations_cannot_be_had() {
    for agent_file in [
        switched_off("earlier"),
        switched_off("earlier") + &switched_off("current"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let (state, storage, captured) = state_with(vec![replied()], root.path());
        let attended = attended_conversation(&storage, &[(Role::User, "I keep bees.")]).await;
        choose_model(&storage, &attended, "earlier").await;
        write_agent_file(root.path(), &attended.agent_id, &agent_file);

        assert_eq!(sweep_at(&state, later()).await, 0, "{agent_file}");

        assert!(models_asked(&captured).is_empty(), "{agent_file}");
        let kept = retry_kept(&storage, &attended).await.expect("a wait");
        assert_eq!(kept.failures, 1);
    }

    // With no choice of its own, and every model its agent had switched off.
    let root = tempfile::tempdir().unwrap();
    let (state, storage, captured) = state_with(vec![replied()], root.path());
    let attended = attended_conversation(&storage, &[(Role::User, "I keep bees.")]).await;
    write_agent_file(
        root.path(),
        &attended.agent_id,
        &(switched_off("earlier") + &switched_off("current")),
    );
    assert_eq!(sweep_at(&state, later()).await, 0);
    assert!(models_asked(&captured).is_empty());

    // A choice an upgrade could not match, and one no longer offered.
    for column in ["unmatched_model_choice", "selected_model_id"] {
        let root = tempfile::tempdir().unwrap();
        let (state, storage, captured) = state_with(vec![replied()], root.path());
        let attended = attended_conversation(&storage, &[(Role::User, "I keep bees.")]).await;
        let id = attended.id.to_string();
        storage
            .with_conn(move |conn| {
                conn.execute(
                    &format!("UPDATE sessions SET {column} = 'gone' WHERE id = ?1"),
                    [id],
                )
            })
            .await
            .unwrap();
        assert_eq!(sweep_at(&state, later()).await, 0, "{column}");
        assert!(models_asked(&captured).is_empty(), "{column}");
    }
}

/// A step before the pass reads the conversation too, so what it asks a model
/// goes to the conversation's, and to none where that is not offered.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_before_a_pass_asks_the_model_the_pass_runs_on() {
    for (chosen, asked) in [("earlier", vec!["earlier", "earlier"]), ("gone", vec![])] {
        let root = tempfile::tempdir().unwrap();
        let provider = Arc::new(Answering::default());
        let (state, storage) =
            state_over(Arc::clone(&provider) as Arc<dyn LlmProvider>, root.path());
        ask_a_model_before_each_pass(&state, root.path()).await;
        let attended = attended_conversation(&storage, &[(Role::User, "I keep bees.")]).await;
        choose_model(&storage, &attended, chosen).await;

        let passes = sweep_at(&state, later()).await;

        assert_eq!(*provider.asked.lock().unwrap(), asked, "{chosen}");
        assert_eq!(passes, asked.len() / 2, "{chosen}");
    }
}

/// A provider that answers a step's completion as it does a pass's turn, and
/// keeps the model each request named.
#[derive(Default)]
struct Answering {
    asked: Mutex<Vec<String>>,
    next_choice: Mutex<Option<(Arc<SqliteStorage>, Session)>>,
    hold_stream: Mutex<Option<Arc<tokio::sync::Notify>>>,
    hold_completion: Mutex<Option<Arc<tokio::sync::Notify>>>,
}

impl Answering {
    fn keep(&self, request: CompletionRequest) {
        let model = request.model.unwrap_or_default();
        self.asked.lock().unwrap().push(model);
    }
}

#[async_trait::async_trait]
impl LlmProvider for Answering {
    fn model_id(&self) -> &str {
        "answering"
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
        self.keep(request);
        let hold = self.hold_completion.lock().unwrap().take();
        if let Some(started) = hold {
            started.notify_one();
            return std::future::pending().await;
        }
        let change = self.next_choice.lock().unwrap().take();
        if let Some((storage, session)) = change {
            choose_model(&storage, &session, "current").await;
        }
        Ok(swage_core::CompletionResponse {
            content: "Read.".into(),
            usage: Some(swage_core::TokenUsage::new(1, 1)),
            finish_reason: FinishReason::Stop,
            provider_stop_reason: None,
            cost: None,
            model: None,
            upstream: None,
        })
    }

    async fn complete_with_tools(
        &self,
        _: swage_core::ToolCompletionRequest,
    ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
        unreachable!("a pass streams")
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        self.keep(request);
        if let Some(started) = self.hold_stream.lock().unwrap().take() {
            started.notify_one();
            return Box::pin(futures::stream::pending());
        }
        Box::pin(futures::stream::iter(replied()))
    }
}

/// Serve a turn graph with a step before the curator that hands the pass's
/// brief to its model.
async fn ask_a_model_before_each_pass(state: &AppState, root: &std::path::Path) {
    use swage_protocol::client::turn_graph::{
        RevisionActivation, StepFiller, StepPosition, TurnGraph, TurnSlot, TurnStep,
    };
    let plugin = root.join("brief-reader");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.toml"),
        "name = \"brief-reader\"\nversion = \"1\"\ndescription = \"Reads each brief.\"\nscript = \"plugin.js\"\ngrants = [\"model\"]\n[[provides.slots]]\nname = \"read\"\n",
    )
    .unwrap();
    std::fs::write(
        plugin.join("plugin.js"),
        r#"swage.provide.slot("read", async ({ brief }) => {
            await swage.complete({ messages: [{ role: "user", content: brief }] });
            return { brief };
        });"#,
    )
    .unwrap();
    state.plugins.install(&plugin, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("brief-reader", None, true, None)
        .await
        .unwrap();
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    let body = graph
        .steps
        .iter()
        .position(|step| step.slot == TurnSlot::Curator)
        .unwrap();
    graph.steps.insert(
        body,
        TurnStep {
            id: "read".into(),
            slot: TurnSlot::Curator,
            position: StepPosition::Before,
            filler: StepFiller::Plugin {
                name: "brief-reader".into(),
            },
            placed_by: None,
        },
    );
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{:?}",
        revision.failure
    );
}

/// An instruction from Settings follows no conversation.
#[tokio::test(flavor = "multi_thread")]
async fn an_instruction_runs_on_the_configured_model() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, captured) = state_with(vec![replied()], root.path());
    let attended = attended_conversation(&storage, &[(Role::User, "I keep bees.")]).await;
    choose_model(&storage, &attended, "earlier").await;

    apply_instruction(&state, attended.topic_id, "Forget the bees.")
        .await
        .unwrap();

    assert_eq!(models_asked(&captured), ["current"]);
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
    // Quiet for longer than the configured minute well before any wait ends,
    // so that only the wait can keep a pass back.
    let mut config = state.active_config();
    config.runtime.memory.curator_idle_minutes = 1;
    *state.runtime_config.write().unwrap() = config;
    let mut now = Utc::now() + Duration::minutes(2);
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
        now = kept.not_before;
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

/// A sweep reaches a conversation's later threads only while it has passes
/// left, and the next takes up where it stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_with_many_branches_is_read_over_several_sweeps() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, captured) = state_with((0..5).map(|_| replied()).collect(), root.path());
    let attended = attended_conversation(&storage, &[(Role::User, "I live in Leeds.")]).await;
    branch_saying(&storage, &attended, PASSES_PER_SWEEP + 1).await;

    assert_eq!(sweep_at(&state, later()).await, PASSES_PER_SWEEP);
    assert_eq!(captured.lock().unwrap().len(), PASSES_PER_SWEEP);
    assert_eq!(sweep_at(&state, later()).await, 2);
    assert_eq!(sweep_at(&state, later()).await, 0);
}

/// Part `count` branches from the conversation's first message, each with
/// something said on it.
async fn branch_saying(storage: &Arc<SqliteStorage>, attended: &Session, count: usize) {
    let first_line = resolve_thread_for_session(storage.as_ref(), attended.id, None)
        .await
        .unwrap();
    let said = storage
        .list_messages_by_thread(first_line.id)
        .await
        .unwrap();
    for _ in 0..count {
        let branch = ThreadStore::create_branch(storage.as_ref(), first_line.id, said[0].id, false)
            .await
            .unwrap();
        storage
            .append_message(swage_storage::fixtures::append_message(
                branch.child_thread_id,
                Role::User,
                "My cat is called Tom.",
            ))
            .await
            .unwrap();
    }
}

/// A pass that completes ends the run of failures, though a later branch of
/// the same conversation then fails.
#[tokio::test(flavor = "multi_thread")]
async fn a_completed_pass_ends_the_wait_though_a_later_branch_fails() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, _) = state_with(vec![failed(), replied(), failed()], root.path());
    let attended = attended_conversation(&storage, &[(Role::User, "I live in Leeds.")]).await;
    branch_saying(&storage, &attended, 1).await;

    sweep_at(&state, later()).await;
    sweep_at(&state, later()).await;

    let kept = retry_kept(&storage, &attended).await.expect("a wait");
    assert_eq!(kept.failures, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sweep_reads_the_conversations_spoken_in_last_first() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, _) = state_with((0..3).map(|_| replied()).collect(), root.path());
    let mut spoken = Vec::new();
    for hours_ago in [1, 5, 2, 4, 3] {
        let session = attended_conversation(&storage, &[(Role::User, "I live in Leeds.")]).await;
        let (id, at) = (session.id, Utc::now() - Duration::hours(hours_ago));
        storage
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE messages SET created_at = ?1
                     WHERE thread_id IN (SELECT id FROM threads WHERE session_id = ?2)",
                    [at.to_rfc3339(), id.to_string()],
                )
            })
            .await
            .unwrap();
        spoken.push((hours_ago, session));
    }

    sweep_at(&state, Utc::now()).await;

    for (hours_ago, session) in spoken {
        let session = storage.get_session(session.id).await.unwrap().unwrap();
        assert_eq!(
            !metadata_positions(&session).is_empty(),
            hours_ago <= 3,
            "spoken in {hours_ago} hours ago"
        );
    }
}

/// The curator's configured model is its topic's where the topic names one,
/// and a choice an upgrade could not match holds no pass back.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_runs_on_its_topics_model_over_an_unmatched_choice() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, captured) = state_with(vec![replied()], root.path());
    let topic = TopicStore::create(
        storage.as_ref(),
        swage_storage::NewTopic {
            name: "Plans".into(),
            slug: "plans".into(),
        },
    )
    .await
    .unwrap();
    let topic_dir = topic.location().data_dir(root.path());
    std::fs::create_dir_all(&topic_dir).unwrap();
    std::fs::write(
        topic_dir.join("config.toml"),
        "[models]\ndefault = \"earlier\"\n",
    )
    .unwrap();
    let attended =
        attended_conversation_in(&storage, topic.id, &[(Role::User, "I live in Leeds.")]).await;
    let curator = curator_session_for(&state, &mut attended.clone())
        .await
        .unwrap();
    storage
        .with_conn(move |conn| {
            conn.execute(
                "UPDATE sessions SET unmatched_model_choice = 'legacy' WHERE id = ?1",
                [curator.to_string()],
            )
        })
        .await
        .unwrap();

    assert_eq!(sweep_at(&state, later()).await, 1);

    assert_eq!(models_asked(&captured), ["earlier"]);
    let curator = storage.get_session(curator).await.unwrap().unwrap();
    assert_eq!(curator.unmatched_model_choice.as_deref(), Some("legacy"));
}

/// A curator session a person is using refuses its pass before it begins, so
/// it costs the sweep nothing and says nothing of whether the next would fail.
#[tokio::test(flavor = "multi_thread")]
async fn a_curator_session_in_use_leaves_no_wait_and_the_sweep_its_passes() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, _) = state_with((0..3).map(|_| replied()).collect(), root.path());
    for _ in 0..PASSES_PER_SWEEP {
        attended_conversation(&storage, &[(Role::User, "I keep bees.")]).await;
    }
    let attended = attended_conversation(&storage, &[(Role::User, "I live in Leeds.")]).await;
    let curator = curator_session_on(&state, &attended, "earlier").await;
    state
        .occupy_session(curator, CancellationToken::new())
        .await;

    assert_eq!(sweep_at(&state, later()).await, PASSES_PER_SWEEP);

    assert_eq!(retry_kept(&storage, &attended).await, None);
}

/// A provider whose gateway begins to stop as it is asked.
struct StoppedWhileAsked {
    stopping: CancellationToken,
    asked: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl LlmProvider for StoppedWhileAsked {
    fn model_id(&self) -> &str {
        "stopped-while-asked"
    }

    async fn complete(
        &self,
        _: CompletionRequest,
    ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
        unreachable!("a pass streams")
    }

    async fn complete_with_tools(
        &self,
        _: swage_core::ToolCompletionRequest,
    ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
        unreachable!("a pass streams")
    }

    fn stream(
        &self,
        _: CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.stopping.cancel();
        Box::pin(futures::stream::iter(failed()))
    }
}

/// A pass the stopping gateway ended is no failure, and none follows it.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_the_stopping_gateway_ended_leaves_no_wait_and_is_the_last() {
    let root = tempfile::tempdir().unwrap();
    let stopping = CancellationToken::new();
    let provider = Arc::new(StoppedWhileAsked {
        stopping: stopping.clone(),
        asked: Default::default(),
    });
    let (state, storage) = state_over(Arc::clone(&provider) as Arc<dyn LlmProvider>, root.path());
    let mut conversations = Vec::new();
    for _ in 0..2 {
        conversations
            .push(attended_conversation(&storage, &[(Role::User, "I live in Leeds.")]).await);
    }

    let passes = curate_due_sessions(&state, later(), stopping)
        .await
        .unwrap();

    assert_eq!(passes, 0);
    assert_eq!(provider.asked.load(Ordering::SeqCst), 1);
    for attended in &conversations {
        assert_eq!(retry_kept(&storage, attended).await, None);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_choice_changed_by_a_step_applies_only_to_the_next_pass() {
    let root = tempfile::tempdir().unwrap();
    let provider = Arc::new(Answering::default());
    let (state, storage) = state_over(provider.clone(), root.path());
    ask_a_model_before_each_pass(&state, root.path()).await;
    let attended = attended_conversation(&storage, &[(Role::User, "I keep bees.")]).await;
    choose_model(&storage, &attended, "earlier").await;
    *provider.next_choice.lock().unwrap() = Some((storage.clone(), attended.clone()));
    assert_eq!(sweep_at(&state, later()).await, 1);
    say_more(&storage, &attended, "Two hives.").await;
    assert_eq!(sweep_at(&state, later()).await, 1);
    assert_eq!(
        *provider.asked.lock().unwrap(),
        ["earlier", "earlier", "current", "current"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_curator_plugins_own_completion_uses_the_pass_model() {
    let root = tempfile::tempdir().unwrap();
    let provider = Arc::new(Answering::default());
    let (state, storage) = state_over(provider.clone(), root.path());
    ask_a_model_in_curator_body(&state, root.path()).await;
    let attended = attended_conversation(&storage, &[(Role::User, "I keep bees.")]).await;
    choose_model(&storage, &attended, "earlier").await;
    assert_eq!(sweep_at(&state, later()).await, 1);
    assert_eq!(*provider.asked.lock().unwrap(), ["earlier", "earlier"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_pass_waits_for_new_words_then_reads_both_stretches() {
    let root = tempfile::tempdir().unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(Answering::default());
    *provider.hold_stream.lock().unwrap() = Some(started.clone());
    let (state, storage) = state_over(provider.clone(), root.path());
    let attended = attended_conversation(&storage, &[(Role::User, "I keep bees.")]).await;
    let curator = curator_session_on(&state, &attended, "current").await;
    let first = tokio::spawn({
        let state = state.clone();
        async move { sweep_at(&state, later()).await }
    });
    tokio::time::timeout(crate::test_support::HANG_BOUND, started.notified())
        .await
        .unwrap();
    crate::turn::cancel_turn(&state, curator).await.unwrap();
    assert_eq!(first.await.unwrap(), 0);
    assert_eq!(retry_kept(&storage, &attended).await, None);
    assert_eq!(sweep_at(&state, later() + Duration::days(1)).await, 0);
    say_more(&storage, &attended, "Two hives.").await;
    let fresh = storage.get_session(attended.id).await.unwrap().unwrap();
    let passes = curate_attended_session(&state, &fresh, &mut sweep())
        .await
        .unwrap();
    assert_eq!(passes.len(), 1);
    let turn = storage.get_turn(passes[0].turn_id).await.unwrap().unwrap();
    let brief = turn.user_input.unwrap();
    assert!(
        brief.contains("I keep bees.") && brief.contains("Two hives."),
        "{brief}"
    );
    assert_eq!(provider.asked.lock().unwrap().len(), 2);
}

async fn ask_a_model_in_curator_body(state: &AppState, root: &std::path::Path) {
    super::slot_tests::install_curator(state, root, r#"swage.provide.slot("curator", async ({brief}) => {
        await swage.complete({ messages: [{ role: "user", content: brief }] });
        const turn = await swage.runTurn({message: brief});
        return {curator_session_id: turn.session_id, turn_id: turn.turn_id, reply: turn.reply, entries_written: []};
    });"#, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_reaches_a_curator_step_and_a_plugin_completion_before_the_turn() {
    for body in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let provider = Arc::new(Answering::default());
        *provider.hold_completion.lock().unwrap() = Some(started.clone());
        let (state, storage) = state_over(provider.clone(), root.path());
        if body {
            ask_a_model_in_curator_body(&state, root.path()).await;
        } else {
            ask_a_model_before_each_pass(&state, root.path()).await;
        }
        let attended = attended_conversation(&storage, &[(Role::User, "I keep bees.")]).await;
        let curator = curator_session_on(&state, &attended, "current").await;
        stop_during_preparation(&state, &storage, &attended, curator, &started).await;
        assert_eq!(*provider.asked.lock().unwrap(), ["current"]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_a_pass_while_it_discovers_the_api_leaves_no_retry() {
    let asked = Arc::new(tokio::sync::Notify::new());
    let notify = asked.clone();
    let router = axum::Router::new().fallback(move || {
        notify.notify_one();
        std::future::pending::<String>()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let root = tempfile::tempdir().unwrap();
    let (state, storage, captured) = state_with(vec![replied()], root.path());
    let attended = attended_conversation(&storage, &[(Role::User, "I keep bees.")]).await;
    let curator = curator_session_on(&state, &attended, "current").await;
    write_agent_file(
        root.path(),
        &attended.agent_id,
        &format!("[providers.entries.local]\nprotocol = \"openai\"\nbase_url = {url:?}\n"),
    );
    state.model_checks.start();
    stop_during_preparation(&state, &storage, &attended, curator, &asked).await;
    state.model_checks.stop();
    state.model_checks.drained().await;
    assert!(models_asked(&captured).is_empty());
}

async fn stop_during_preparation(
    state: &AppState,
    storage: &SqliteStorage,
    attended: &Session,
    curator: Uuid,
    asked: &tokio::sync::Notify,
) {
    let first = tokio::spawn({
        let state = state.clone();
        async move { sweep_at(&state, later()).await }
    });
    tokio::time::timeout(crate::test_support::HANG_BOUND, asked.notified())
        .await
        .expect("the curator started a model request");
    let turn_id =
        crate::turn::cancel_turn_for(state, curator, crate::turn::STOPPED_BY_PERSON.into())
            .await
            .unwrap()
            .expect("Stop reaches the curator during preparation")
            .turn
            .expect("the curator's turn was running");
    let ended = tokio::time::timeout(crate::test_support::HANG_BOUND, first).await;
    assert_eq!(
        ended
            .expect("the pass ends before the model answers")
            .unwrap(),
        0
    );
    assert_eq!(
        storage.get_turn(turn_id).await.unwrap().unwrap().state,
        swage_storage::TurnState::Cancelled
    );
    assert!(!state.turn_ownership.session(curator).is_held().await);
    assert_eq!(retry_kept(storage, attended).await, None);
    assert_eq!(sweep_at(state, later() + Duration::days(1)).await, 0);
}

/// The curator's own completion and the pass's turn are one piece of work: a
/// key refused in the first is not sent again by the second.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_refused_in_a_pass_is_sent_once() {
    let (url, received) = crate::test_support::spawn_endpoint_refusing_every_key().await;
    let root = tempfile::tempdir().unwrap();
    let (state, storage) = state_over(Arc::new(Answering::default()), root.path());
    crate::test_support::save_one_model_at(&state, &url).await;
    super::slot_tests::install_curator(
        &state,
        root.path(),
        r#"swage.provide.slot("curator", async ({ brief }) => {
            try { await swage.complete({ messages: [{ role: "user", content: brief }] }); }
            catch (_) {}
            const turn = await swage.runTurn({ message: brief });
            return {
                curator_session_id: turn.session_id,
                turn_id: turn.turn_id,
                reply: turn.reply,
                entries_written: [],
            };
        });"#,
        false,
    )
    .await;
    let topic = storage.general_scope().await.unwrap();
    let pass = apply_instruction(&state, topic.id, "I keep bees.").await;
    assert!(pass.is_err());
    assert_eq!(received.load(Ordering::SeqCst), 1);
}
