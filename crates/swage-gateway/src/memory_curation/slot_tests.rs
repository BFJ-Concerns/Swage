//! The curator slot filled by a plugin: the shipped curator, a variant
//! naming its own instructions, and the ways a plugin's pass gives way to the
//! built-in or fails.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use swage_core::{CompletionRequest, FinishReason, Role, StreamChunk};
use swage_protocol::client::turn_graph::{
    HookAttachment, HookMode, HookPoint, RevisionActivation, StepFiller, TurnGraph, TurnSlot,
};
use swage_provider::LlmProvider;
use swage_storage::SqliteStorage;
use swage_storage::store::{
    AuditStore, MessageStore, SessionStore, Storage, TopicStore, TurnStore,
};

use super::*;
use crate::test_support::CapturingMultiRoundProvider;
use crate::tool::memory::{MemoryReadTool, MemoryWriteTool};

type Captured = Arc<Mutex<Vec<CompletionRequest>>>;

async fn state_with(
    rounds: Vec<Vec<StreamChunk>>,
    root: &std::path::Path,
) -> (AppState, Arc<SqliteStorage>, Captured) {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let (provider, captured) = CapturingMultiRoundProvider::new(rounds);
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(MemoryReadTool) as Arc<dyn crate::tool::Tool>,
            Arc::new(MemoryWriteTool) as Arc<dyn crate::tool::Tool>,
        ]),
        None,
        root.to_path_buf(),
    );
    (state, storage, captured)
}

fn write_then_reply(reply: &str) -> Vec<Vec<StreamChunk>> {
    vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "write-1".into(),
                name: "memory_write".into(),
                arguments: json!({
                    "reference": "general/profile",
                    "summary": "Who the operator is.",
                    "body": "Prefers British spelling (settings instruction, 2026-12-08).",
                }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: reply.into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]
}

/// Every shipped plugin installed as the gateway's startup installs them;
/// revision 0 of the graph names the shipped curator.
async fn install_shipped(state: &AppState, root: &std::path::Path) {
    crate::shipped_plugins::regenerate(root).await.unwrap();
    let names: Vec<&str> = crate::shipped_plugins::SHIPPED_PLUGINS
        .iter()
        .map(|plugin| plugin.name)
        .collect();
    state
        .plugins
        .install_shipped(&crate::shipped_plugins::root(root), &names, &[])
        .await;
}

/// A curator plugin `name` with `script`, enabled, and a revision naming it
/// as the curator slot's filler, every other slot the kernel's own. With
/// `hook`, the same plugin also observes `turn_start`.
async fn install_curator(state: &AppState, root: &std::path::Path, script: &str, hook: bool) {
    let name = "worded-curator";
    let directory = root.join(name);
    std::fs::create_dir_all(&directory).unwrap();
    let hooks = if hook {
        "\n[[provides.hooks]]\npoint = \"turn_start\"\nmode = \"observe\""
    } else {
        ""
    };
    std::fs::write(
        directory.join("plugin.toml"),
        format!(
            "name = \"{name}\"\nversion = \"1\"\ndescription = \"Curates.\"\nscript = \"plugin.js\"\ngrants = [\"run_turn\"]\n[[provides.slots]]\nname = \"curator\"{hooks}"
        ),
    )
    .unwrap();
    std::fs::write(directory.join("plugin.js"), script).unwrap();
    state.plugins.install(&directory, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement(name, None, true, None)
        .await
        .unwrap();
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = if step.slot == TurnSlot::Curator {
            StepFiller::Plugin { name: name.into() }
        } else {
            StepFiller::Builtin
        };
    }
    if hook {
        graph.hooks.push(HookAttachment {
            point: HookPoint::TurnStart,
            plugin: name.into(),
            mode: HookMode::Observe,
            function: None,
            placed_by: None,
        });
    }
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{:?}",
        revision.failure
    );
}

fn system_text(captured: &Captured) -> String {
    captured
        .lock()
        .unwrap()
        .first()
        .expect("the curator's turn reached the model")
        .messages
        .iter()
        .filter(|message| message.role() == Role::System)
        .map(|message| message.text_content())
        .collect()
}

async fn prompt_draws(storage: &SqliteStorage, session_id: Uuid) -> usize {
    storage
        .list_audit_events_by_session(session_id)
        .await
        .unwrap()
        .iter()
        .filter(|event| event.entity_id == crate::experimentation::LOCATION_MEMORY_CURATOR_PROMPT)
        .count()
}

const DEFINITION_OPENING: &str = "You keep your operator's memory";

/// The visits recorded to the curator slot's body, in the order written.
async fn curator_visits(storage: &SqliteStorage) -> Vec<Value> {
    let mut visits: Vec<_> = storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| {
            event.event_kind == "turn_graph_step"
                && event.metadata["site"] == "curator"
                && event.metadata["step"]
                    .get("position")
                    .is_none_or(|position| position == "body")
        })
        .collect();
    visits.sort_by_key(|event| event.created_at);
    visits.into_iter().map(|event| event.metadata).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_shipped_curator_runs_the_pass_under_the_definitions_instructions() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, captured) =
        state_with(write_then_reply("Updated your profile."), root.path()).await;
    install_shipped(&state, root.path()).await;
    let topic = storage.general_scope().await.unwrap();

    let pass = apply_instruction(&state, topic.id, "I prefer British spelling.")
        .await
        .expect("pass");

    assert_eq!(pass.served.served, "plugin memory-curator");
    assert_eq!(pass.served.fallback, None);
    assert_eq!(pass.reply, "Updated your profile.");
    assert_eq!(pass.entries_written[0].to_string(), "general/profile");
    assert!(system_text(&captured).contains(DEFINITION_OPENING));
    assert_eq!(
        prompt_draws(&storage, pass.curator_session_id).await,
        1,
        "the definition's own instructions served, so their draw is recorded"
    );
    let curated = storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.event_kind == "memory_curated")
        .expect("the pass is recorded");
    assert_eq!(
        curated.metadata["curator"]["served"],
        "plugin memory-curator"
    );
    let visits = curator_visits(&storage).await;
    assert_eq!(visits.len(), 1, "{visits:?}");
    assert_eq!(visits[0]["outcome"], "completed");
    assert_eq!(visits[0]["implementation"], "plugin memory-curator");
    assert_eq!(visits[0]["turn_id"], json!(pass.turn_id));
    assert!(
        visits[0]["input"]["brief"]
            .as_str()
            .is_some_and(|brief| brief.contains("British spelling")),
        "{visits:?}"
    );
    assert_eq!(visits[0]["result"]["reply"], "Updated your profile.");
    let shipped = state
        .plugins
        .summary("memory-curator")
        .expect("the curator is listed among the plugins");
    assert_eq!(
        shipped.provenance,
        swage_protocol::client::plugin::PluginProvenance::Shipped
    );
}

/// Switching the curator's plugin off, for the install or for one topic,
/// stops every pass there, asked or unasked: the built-in curator does not
/// run in its place. Switched back on, the conversation is curated.
#[tokio::test(flavor = "multi_thread")]
async fn a_curator_plugin_switched_off_runs_no_pass_where_it_is_off() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, captured) = state_with(write_then_reply("Noted."), root.path()).await;
    install_shipped(&state, root.path()).await;
    let attended = super::tests::attended_conversation(
        &storage,
        &[(Role::User, "I prefer British spelling.")],
    )
    .await;
    let later = Utc::now() + Duration::minutes(11);

    for topic in [None, Some(attended.topic_id)] {
        state
            .plugins
            .set_enablement("memory-curator", None, topic.is_some(), None)
            .await
            .unwrap();
        if let Some(topic) = topic {
            state
                .plugins
                .set_enablement("memory-curator", Some(topic), false, None)
                .await
                .unwrap();
        }
        assert!(
            sessions_due_for_curation(&state, later)
                .await
                .unwrap()
                .is_empty(),
            "switched off for {topic:?}, no conversation there is due"
        );
        assert_eq!(curate_sessions(&state, vec![attended.clone()]).await, 0);
        let refused = apply_instruction(&state, attended.topic_id, "Note my spelling.")
            .await
            .expect_err("an instruction is refused where the curator's plugin is off");
        assert!(refused.to_string().contains("switched off"), "{refused}");
        assert!(
            captured.lock().unwrap().is_empty(),
            "no curator turn reached the model"
        );
    }

    state
        .plugins
        .set_enablement("memory-curator", Some(attended.topic_id), true, None)
        .await
        .unwrap();
    let due = sessions_due_for_curation(&state, later).await.unwrap();
    assert_eq!(
        due.iter().map(|session| session.id).collect::<Vec<_>>(),
        vec![attended.id]
    );
    assert_eq!(curate_sessions(&state, due).await, 1);
    let curated = storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.event_kind == "memory_curated")
        .expect("the pass is recorded");
    assert_eq!(
        curated.metadata["curator"]["served"],
        "plugin memory-curator"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_curator_naming_its_own_instructions_runs_under_them_and_draws_no_prompt() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, captured) =
        state_with(write_then_reply("Updated your profile."), root.path()).await;
    install_curator(
        &state,
        root.path(),
        r#"swage.provide.slot("curator", async (input) => {
            const turn = await swage.runTurn({ message: input.brief, instructions: "Keep the memory tidy." });
            return {
                curator_session_id: turn.session_id,
                turn_id: turn.turn_id,
                reply: turn.reply,
                entries_written: turn.tool_calls
                    .filter((call) => call.name === "memory_write" && call.succeeded)
                    .map((call) => " " + call.arguments.reference),
            };
        });"#,
        false,
    )
    .await;
    let topic = storage.general_scope().await.unwrap();

    let pass = apply_instruction(&state, topic.id, "I prefer British spelling.")
        .await
        .expect("a reference the store reads as the recorded page matches it");

    assert_eq!(pass.served.served, "plugin worded-curator");
    let system = system_text(&captured);
    assert!(system.contains("Keep the memory tidy."), "{system}");
    assert!(!system.contains(DEFINITION_OPENING), "{system}");
    assert_eq!(prompt_draws(&storage, pass.curator_session_id).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_curator_that_ends_before_its_turn_gives_way_to_the_built_in() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, _) =
        state_with(write_then_reply("Updated your profile."), root.path()).await;
    install_curator(
        &state,
        root.path(),
        r#"swage.provide.slot("curator", () => { throw new Error("not today"); });"#,
        false,
    )
    .await;
    let topic = storage.general_scope().await.unwrap();

    let pass = apply_instruction(&state, topic.id, "I prefer British spelling.")
        .await
        .expect("the built-in runs the pass");

    assert_eq!(pass.served.served, "builtin");
    assert!(
        pass.served
            .fallback
            .as_deref()
            .is_some_and(|reason| reason.contains("not today")),
        "{:?}",
        pass.served
    );
    assert_eq!(pass.reply, "Updated your profile.");
    assert_eq!(pass.entries_written[0].to_string(), "general/profile");
    let visits = curator_visits(&storage).await;
    assert_eq!(visits.len(), 1, "{visits:?}");
    assert_eq!(visits[0]["outcome"], "completed");
    assert_eq!(visits[0]["implementation"], "builtin");
    assert!(
        visits[0]["fallback"]
            .as_str()
            .is_some_and(|reason| reason.contains("not today")),
        "the plugin's throw is recorded as why the built-in served: {visits:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_curator_that_fails_after_its_turn_fails_the_pass_and_nothing_reruns_it() {
    let root = tempfile::tempdir().unwrap();
    let mut rounds = write_then_reply("Updated your profile.");
    rounds.extend(write_then_reply("A rerun."));
    let (state, storage, captured) = state_with(rounds, root.path()).await;
    install_curator(
        &state,
        root.path(),
        r#"swage.provide.slot("curator", async (input) => {
            await swage.runTurn({ message: input.brief });
            throw new Error("lost my place");
        });"#,
        false,
    )
    .await;
    let topic = storage.general_scope().await.unwrap();

    let error = apply_instruction(&state, topic.id, "I prefer British spelling.")
        .await
        .expect_err("the pass fails");
    assert!(error.to_string().contains("lost my place"), "{error}");
    assert_eq!(
        captured.lock().unwrap().len(),
        2,
        "the turn's two rounds ran once"
    );
    let visits = curator_visits(&storage).await;
    assert_eq!(visits.len(), 1, "{visits:?}");
    assert_eq!(visits[0]["outcome"], "failed");
    assert!(
        visits[0]["implementation"]
            .as_str()
            .is_some_and(|served| served.starts_with("plugin ")),
        "{visits:?}"
    );
    assert!(
        visits[0]["failure"]
            .as_str()
            .is_some_and(|failure| failure.contains("lost my place")),
        "{visits:?}"
    );
}

/// A curator that asks for a second turn, answering with what it was told,
/// and naming `entries` as the pages written.
fn asks_twice(entries: &str) -> String {
    format!(
        r#"swage.provide.slot("curator", async (input) => {{
            const turn = await swage.runTurn({{ message: input.brief }});
            let second = "ran";
            try {{ await swage.runTurn({{ message: "again" }}); }} catch (error) {{ second = error.message; }}
            return {{
                curator_session_id: turn.session_id,
                turn_id: turn.turn_id,
                reply: second,
                entries_written: {entries},
            }};
        }});"#
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_turn_in_one_pass_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let mut rounds = write_then_reply("Updated your profile.");
    rounds.extend(write_then_reply("A second turn."));
    let (state, storage, captured) = state_with(rounds, root.path()).await;
    install_curator(
        &state,
        root.path(),
        &asks_twice(r#"["general/profile"]"#),
        false,
    )
    .await;
    let topic = storage.general_scope().await.unwrap();

    let pass = apply_instruction(&state, topic.id, "I prefer British spelling.")
        .await
        .expect("pass");
    assert!(pass.reply.contains("one turn"), "{}", pass.reply);
    assert_eq!(
        captured.lock().unwrap().len(),
        2,
        "one turn reached the model"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_its_turn_contradicts_fails_the_pass() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, _) =
        state_with(write_then_reply("Updated your profile."), root.path()).await;
    install_curator(
        &state,
        root.path(),
        &asks_twice(r#"["general/elsewhere"]"#),
        false,
    )
    .await;
    let topic = storage.general_scope().await.unwrap();

    let error = apply_instruction(&state, topic.id, "I prefer British spelling.")
        .await
        .expect_err("the answer names a page the turn did not write");
    assert!(
        error.to_string().contains("does not match the pass"),
        "{error}"
    );
    let curated = storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.event_kind == "memory_curated")
        .count();
    assert_eq!(curated, 0, "a contradicted pass is not recorded as curated");
    let visits = curator_visits(&storage).await;
    assert_eq!(visits.len(), 1, "{visits:?}");
    assert_eq!(visits[0]["outcome"], "failed");
    assert!(
        visits[0]["failure"]
            .as_str()
            .is_some_and(|failure| failure.contains("does not match the pass")),
        "{visits:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_that_would_call_back_into_its_plugin_is_refused_and_the_built_in_runs() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, _) =
        state_with(write_then_reply("Updated your profile."), root.path()).await;
    install_curator(
        &state,
        root.path(),
        r#"swage.provide.slot("curator", async (input) => {
            await swage.runTurn({ message: input.brief });
            return {};
        });
        swage.provide.hook("turn_start", () => ({ action: "continue" }));"#,
        true,
    )
    .await;
    let topic = storage.general_scope().await.unwrap();

    let pass = apply_instruction(&state, topic.id, "I prefer British spelling.")
        .await
        .expect("the built-in runs the pass");
    assert_eq!(pass.served.served, "builtin");
    assert!(
        pass.served
            .fallback
            .as_deref()
            .is_some_and(|reason| reason.contains("turn_start hook")),
        "{:?}",
        pass.served
    );
    assert_eq!(pass.entries_written[0].to_string(), "general/profile");
}

type Switch = Arc<Mutex<Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>>>>;

/// A capturing provider that, at its first round, runs `switch` before it
/// answers: what the person does while a pass is at the model.
struct SwitchingAtFirstRound {
    inner: CapturingMultiRoundProvider,
    switch: Switch,
}

#[async_trait::async_trait]
impl LlmProvider for SwitchingAtFirstRound {
    fn model_id(&self) -> &str {
        self.inner.model_id()
    }

    fn provider_request_snapshot(&self, request: &CompletionRequest, stream: bool) -> Value {
        self.inner.provider_request_snapshot(request, stream)
    }

    async fn complete(
        &self,
        request: CompletionRequest,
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
        request: CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        use futures::StreamExt;
        let chunks = self.inner.stream(request);
        match self.switch.lock().unwrap().take() {
            Some(switch) => Box::pin(
                futures::stream::once(switch)
                    .filter_map(|()| std::future::ready(None))
                    .chain(chunks),
            ),
            None => chunks,
        }
    }
}

fn reply_rounds(count: usize) -> Vec<Vec<StreamChunk>> {
    (0..count)
        .map(|_| {
            vec![
                StreamChunk::Delta {
                    content: "Nothing new.".into(),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop),
                },
            ]
        })
        .collect()
}

/// Switching the curator off while one thread's pass is at the model — its
/// plugin for the install or for the conversation's topic, or the Settings
/// switch — lets that pass finish and begins none on the conversation's
/// later threads.
#[tokio::test(flavor = "multi_thread")]
async fn a_curator_plugin_switched_off_during_a_pass_begins_no_pass_on_a_later_branch() {
    for how in ["install", "topic", "settings"] {
        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let (inner, captured) = CapturingMultiRoundProvider::new(reply_rounds(3));
        let switch: Switch = Arc::new(Mutex::new(None));
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(SwitchingAtFirstRound {
                inner,
                switch: Arc::clone(&switch),
            }) as Arc<dyn LlmProvider>,
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![
                Arc::new(MemoryReadTool) as Arc<dyn crate::tool::Tool>,
                Arc::new(MemoryWriteTool) as Arc<dyn crate::tool::Tool>,
            ]),
            None,
            root.path().to_path_buf(),
        );
        install_shipped(&state, root.path()).await;
        let attended =
            super::tests::attended_conversation(&storage, &[(Role::User, "I live in York.")]).await;
        let first_line = resolve_thread_for_session(storage.as_ref(), attended.id, None)
            .await
            .unwrap();
        let said = storage
            .list_messages_by_thread(first_line.id)
            .await
            .unwrap();
        let branch = ThreadStore::create_branch(storage.as_ref(), first_line.id, said[0].id, false)
            .await
            .unwrap();
        storage
            .append_message(swage_storage::model::AppendMessage {
                client_id: None,
                thread_id: branch.child_thread_id,
                turn_id: None,
                role: Role::User,
                origin: MessageOrigin::User,
                delivered: false,
                content: "My cat is called Tom.".into(),
                attachments: Vec::new(),
                agent_id: "gateway".into(),
            })
            .await
            .unwrap();
        let switching = state.clone();
        let topic = attended.topic_id;
        *switch.lock().unwrap() = Some(Box::pin(async move {
            let plugins = &switching.plugins;
            match how {
                "install" => plugins.set_enablement("memory-curator", None, false, None),
                "topic" => plugins.set_enablement("memory-curator", Some(topic), false, None),
                _ => {
                    let mut config = switching.active_config();
                    config.runtime.memory.curator = false;
                    *switching.runtime_config.write().unwrap() = config;
                    return;
                }
            }
            .await
            .unwrap();
        }));

        let attended = storage.get_session(attended.id).await.unwrap().unwrap();
        let passes = curate_attended_session(&state, &attended).await.unwrap();

        assert_eq!(passes.len(), 1, "switched off by {how}");
        assert_eq!(passes[0].served.served, "plugin memory-curator");
        assert_eq!(
            captured.lock().unwrap().len(),
            1,
            "no pass on the branch reached the model, switched off by {how}"
        );
    }
}

/// A pass admitted before the curator's plugin was switched off does not
/// run on the built-in in its place: it fails, its turn settled, and
/// nothing reaches the model.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_whose_curator_plugin_was_switched_off_after_admission_fails() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, captured) = state_with(reply_rounds(1), root.path()).await;
    install_shipped(&state, root.path()).await;
    let topic = storage.general_scope().await.unwrap();
    let curator_session_id = create_curator_session(&state, topic.id, None)
        .await
        .unwrap();
    state
        .plugins
        .set_enablement("memory-curator", Some(topic.id), false, None)
        .await
        .unwrap();

    let failed = run_curator_turn(
        &state,
        curator_session_id,
        "Read this.".into(),
        None,
        async |pass| Ok(pass),
    )
    .await
    .expect_err("the pass does not run");

    assert!(failed.to_string().contains("switched off"), "{failed}");
    assert!(captured.lock().unwrap().is_empty());
    let thread = resolve_thread_for_session(storage.as_ref(), curator_session_id, None)
        .await
        .unwrap();
    let turns = storage.list_turns_by_thread(thread.id).await.unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].state, swage_storage::model::TurnState::Failed);
}
