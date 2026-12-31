//! What a schedule's check is given to weigh, and what becomes of it where
//! the check comes to nothing.

use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;
use swage_core::{CompletionResponse, FinishReason, ProviderError};
use swage_provider::LlmProvider;
use swage_storage::{
    GateObservation, NewWorkflowRun, NewWorkspaceAttachment, ScheduleStore, SecretStore,
    SqliteStorage, TopicStore, WorkflowStore, WorkspaceAttachmentStore,
};

use super::script::tests::{fixture, request};
use super::*;

/// Answers each check with the next of its replies, or not at all.
struct Checker {
    replies: Mutex<VecDeque<Option<&'static str>>>,
    asked: Mutex<Vec<String>>,
    storage: Arc<SqliteStorage>,
    /// How many endings were still unseen as each check was asked.
    unseen: Mutex<Vec<usize>>,
}

#[async_trait]
impl LlmProvider for Checker {
    fn model_id(&self) -> &str {
        "checker"
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.asked
            .lock()
            .unwrap()
            .push(request.messages[0].text_content());
        let topic = self.storage.general_scope().await.unwrap().id;
        let schedule = self.storage.list_schedules().await.unwrap()[0].id;
        let unseen = self
            .storage
            .list_unacknowledged_workflow_runs(topic, &format!("schedule:{schedule}"), 10)
            .await
            .unwrap()
            .len();
        self.unseen.lock().unwrap().push(unseen);
        let reply = self.replies.lock().unwrap().pop_front().expect("a reply");
        match reply {
            Some(content) => Ok(CompletionResponse {
                content: content.into(),
                usage: None,
                finish_reason: FinishReason::Stop,
                provider_stop_reason: None,
                cost: None,
                model: None,
                upstream: None,
            }),
            None => Err(ProviderError::Network {
                provider: "mock".into(),
                message: "nothing answered".into(),
            }),
        }
    }

    async fn complete_with_tools(
        &self,
        _: swage_core::ToolCompletionRequest,
    ) -> Result<swage_core::ToolCompletionResponse, ProviderError> {
        unreachable!("a check offers no tools")
    }

    fn stream(
        &self,
        _: CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>> {
        unreachable!("a check that skips starts no agent")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_workflows_ending_is_weighed_until_a_check_has_decided() {
    let fixture = fixture(1, |config| {
        config.providers.entries.insert(
            "mock".into(),
            swage_config::ProviderEndpointConfig::default(),
        );
        config.models.entries.insert(
            "small".into(),
            swage_config::ModelEndpointConfig {
                provider_id: "mock".into(),
                model_id: "small-model".into(),
                ..Default::default()
            },
        );
    })
    .await;
    let topic = fixture.storage.general_scope().await.unwrap().id;
    let schedule = create_schedule(
        &fixture.state,
        wire::CreateScheduleRequest {
            gate: Some(GateConfig {
                model: "small".into(),
                criteria: None,
                observations: Vec::new(),
            }),
            session: SessionPolicy::Fresh {
                topic_id: Some(topic),
                agent_id: "gateway".into(),
            },
            script: None,
            ..request("true", ScriptFollowUp::WakeAgent)
        },
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    let ended = fixture
        .storage
        .create_workflow_run(NewWorkflowRun {
            inline_workflow_name: Some("docs-update".into()),
            source: Some("return null;".into()),
            source_hash: "hash".into(),
            budget: serde_json::Value::Null,
            ..swage_storage::fixtures::new_workflow_run(topic)
        })
        .await
        .unwrap();
    fixture
        .storage
        .update_workflow_run_state(ended.id, "completed", None, None, None)
        .await
        .unwrap();
    let skip = Some(r#"{"decision":"skip","reasoning":"nothing to do"}"#);
    let checker = Arc::new(Checker {
        replies: Mutex::new([None, skip, skip].into()),
        asked: Mutex::default(),
        storage: Arc::clone(&fixture.storage),
        unseen: Mutex::default(),
    });
    fixture.state.replace_provider(Arc::clone(&checker) as _);

    let states: Vec<_> = [
        fixture.run(schedule.id).await.state,
        fixture.run(schedule.id).await.state,
        fixture.run(schedule.id).await.state,
    ]
    .into();
    assert_eq!(
        states,
        [
            ScheduleRunState::Failed,
            ScheduleRunState::Skipped,
            ScheduleRunState::Skipped
        ]
    );
    let listed: Vec<bool> = checker
        .asked
        .lock()
        .unwrap()
        .iter()
        .map(|prompt| prompt.contains(&ended.id.to_string()))
        .collect();
    assert_eq!(listed, [true, true, false]);
    // One cut off while it is asked, as by a restart, has seen nothing.
    assert_eq!(*checker.unseen.lock().unwrap(), [1, 1, 0]);
}

/// What becomes of Swage or the schedule while its check is asked.
#[derive(Clone, Copy, PartialEq)]
enum Meanwhile {
    ScheduleDeleted,
    SwageStopping,
}

/// Has `meanwhile` happen as it is asked, then wakes the agent, and counts
/// how often the agent asks anything.
struct WakesTooLate {
    meanwhile: Meanwhile,
    storage: Arc<SqliteStorage>,
    stopping: Arc<std::sync::atomic::AtomicBool>,
    agent_asked: std::sync::atomic::AtomicUsize,
}

impl WakesTooLate {
    fn asked_by_the_agent(&self) {
        self.agent_asked
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait]
impl LlmProvider for WakesTooLate {
    fn model_id(&self) -> &str {
        "checker"
    }

    async fn complete(&self, _: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        match self.meanwhile {
            Meanwhile::ScheduleDeleted => {
                let schedule = self.storage.list_schedules().await.unwrap()[0].id;
                assert!(self.storage.delete_schedule(schedule).await.unwrap());
            }
            Meanwhile::SwageStopping => self
                .stopping
                .store(true, std::sync::atomic::Ordering::Release),
        }
        Ok(CompletionResponse {
            content: r#"{"decision":"run","reasoning":"there is an ending to read"}"#.into(),
            usage: None,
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
    ) -> Result<swage_core::ToolCompletionResponse, ProviderError> {
        self.asked_by_the_agent();
        Err(ProviderError::Network {
            provider: "mock".into(),
            message: "nothing answered".into(),
        })
    }

    fn stream(
        &self,
        _: CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>> {
        self.asked_by_the_agent();
        Box::pin(futures::stream::empty())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_overtaken_by_a_deletion_or_a_stop_wakes_no_agent() {
    for meanwhile in [Meanwhile::ScheduleDeleted, Meanwhile::SwageStopping] {
        let fixture = fixture(0, |config| {
            config.providers.entries.insert(
                "mock".into(),
                swage_config::ProviderEndpointConfig::default(),
            );
            config.models.entries.insert(
                "small".into(),
                swage_config::ModelEndpointConfig {
                    provider_id: "mock".into(),
                    model_id: "small-model".into(),
                    ..Default::default()
                },
            );
        })
        .await;
        let state = &fixture.state;
        let topic = fixture.storage.general_scope().await.unwrap().id;
        let schedule = create_schedule(
            state,
            wire::CreateScheduleRequest {
                gate: Some(GateConfig {
                    model: "small".into(),
                    criteria: None,
                    observations: Vec::new(),
                }),
                script: None,
                ..request("true", ScriptFollowUp::WakeAgent)
            },
            ScheduleCreator::User,
        )
        .await
        .unwrap();
        let ended = fixture
            .storage
            .create_workflow_run(NewWorkflowRun {
                inline_workflow_name: Some("docs-update".into()),
                source: Some("return null;".into()),
                source_hash: "hash".into(),
                budget: serde_json::Value::Null,
                ..swage_storage::fixtures::new_workflow_run(topic)
            })
            .await
            .unwrap();
        fixture
            .storage
            .update_workflow_run_state(ended.id, "completed", None, None, None)
            .await
            .unwrap();
        let provider = Arc::new(WakesTooLate {
            meanwhile,
            storage: Arc::clone(&fixture.storage),
            stopping: Arc::clone(&state.turn_shutdown_started),
            agent_asked: Default::default(),
        });
        state.replace_provider(Arc::clone(&provider) as _);
        let sessions = state.storage.list_by_topic(topic).await.unwrap().len();

        for run in tick_once(state, schedule.next_run_at.unwrap())
            .await
            .unwrap()
        {
            run.await.unwrap();
        }

        assert_eq!(
            provider
                .agent_asked
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(
            state.storage.list_by_topic(topic).await.unwrap().len(),
            sessions,
            "no conversation is opened for an agent that does not start"
        );
        let runs = fixture
            .storage
            .list_schedule_runs(schedule.id)
            .await
            .unwrap();
        if meanwhile == Meanwhile::ScheduleDeleted {
            assert!(runs.is_empty(), "the history goes with its schedule");
            continue;
        }
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].state, ScheduleRunState::Failed);
        assert_eq!(
            runs[0].error_message.as_deref(),
            Some(crate::shutdown::SCHEDULE_INTERRUPTION_REASON)
        );
        assert_eq!(
            runs[0].gate.as_ref().map(|gate| gate.verdict),
            Some(GateVerdict::Run)
        );
        // No agent read the ending the check woke it for, so the next check
        // is given it again.
        assert_eq!(
            fixture
                .storage
                .list_unacknowledged_workflow_runs(topic, &format!("schedule:{}", schedule.id), 10)
                .await
                .unwrap()
                .len(),
            1
        );
    }
}

fn state_in(prompt: &str) -> serde_json::Value {
    let (_, data) = prompt.split_once("\n```json\n").expect("the state");
    let (json, _) = data.split_once("\n```\n").expect("its end");
    serde_json::from_str(json).expect("the state is JSON")
}

/// A check of files in a folder, with `values` stored.
async fn prompt_over(
    folder: &std::path::Path,
    paths: &[&str],
    message: &str,
    criteria: &str,
    values: &[&str],
) -> String {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap().id;
    let attachment = storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id: topic,
            label: "folder".into(),
            path: folder.to_string_lossy().into_owned(),
            permissions: vec!["read".into()],
            is_trusted: true,
        })
        .await
        .unwrap();
    let session = swage_storage::SessionStore::create_session(
        storage.as_ref(),
        swage_storage::NewSession {
            active_workspace_attachment_id: Some(attachment.id),
            ..swage_storage::fixtures::new_session(topic)
        },
    )
    .await
    .unwrap();
    let gate = GateConfig {
        model: "small".into(),
        criteria: Some(criteria.into()),
        observations: paths
            .iter()
            .map(|path| GateObservation::File {
                path: (*path).into(),
            })
            .collect(),
    };
    let schedule = swage_storage::ScheduleStore::create_schedule(
        storage.as_ref(),
        NewSchedule {
            id: Uuid::new_v4(),
            message: message.into(),
            status: ScheduleStatus::Active,
            kind: ScheduleKind::Interval,
            expression: "every 5 minutes".into(),
            terms: Default::default(),
            session_policy: SessionPolicy::Continuation {
                session_id: session.id,
            },
            creator: ScheduleCreator::User,
            delivery_routing: serde_json::json!({}),
            gate: Some(gate.clone()),
            script: None,
            next_run_at: None,
            last_run_at: None,
            limits_handed_on: None,
        },
    )
    .await
    .unwrap();
    let registry = storage.registered_secret_values();
    registry.replace(values.iter().map(|value| (*value).to_owned()).collect());
    let storage: Arc<dyn Storage> = storage;
    let mut digest = read_gate_inputs(&storage, &schedule, &[]).await.unwrap();
    digest.prepare_prompt(&registry, &schedule, &gate)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_value_that_is_also_a_number_leaves_the_check_its_state() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("notes.md"), "n".repeat(7319)).unwrap();
    let prompt = prompt_over(
        folder.path(),
        &["notes.md"],
        "Tidy up.",
        "Run where notes.md has text.",
        &["7319"],
    )
    .await;
    let seen = &state_in(&prompt)["observations"][0];
    assert_eq!(seen["status"], "found");
    // Swage measured the file: it is no value being shown.
    assert_eq!(seen["size_bytes"], 7319);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_value_in_url_form_is_all_the_check_goes_without() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("notes.md"),
        "Sent to ftp://me:pass%2Fword@host today.",
    )
    .unwrap();
    std::fs::write(folder.path().join("pass word.md"), "Kept.").unwrap();
    let prompt = prompt_over(
        folder.path(),
        &["notes.md", "pass word.md"],
        "Fetch ftp://me:pass%2Fword@host and tidy up.",
        "Run where ftp://me:pass%2Fword@host has news.",
        &["pass/word", "pass word"],
    )
    .await;
    let host = "ftp://me:[REDACTED_SECRET]@host";
    assert!(prompt.contains(&format!("Fetch {host} and tidy up.")));
    assert!(prompt.contains(&format!("Run where {host} has news.")));
    let state = state_in(&prompt);
    assert_eq!(
        state["observations"][0]["excerpt"],
        format!("Sent to {host} today.")
    );
    assert_eq!(state["observations"][1]["path"], "[REDACTED_SECRET].md");
    assert_eq!(state["observations"][1]["excerpt"], "Kept.");
    assert!(!prompt.contains("pass"), "{prompt}");
}

/// The reading of a file stops somewhere, and where that is inside a value,
/// neither part of it is shown and what stands around it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_longer_than_a_first_reading_of_a_file_is_not_shown() {
    let folder = tempfile::tempdir().unwrap();
    let key = "QZJKVWXY".repeat(700);
    for (name, before) in [("first.txt", ""), ("later.txt", "To send: ")] {
        std::fs::write(
            folder.path().join(name),
            format!("{before}{key} and then this"),
        )
        .unwrap();
    }
    let prompt = prompt_over(
        folder.path(),
        &["first.txt", "later.txt"],
        "Tidy up.",
        "Run where there is something to send.",
        &[&key],
    )
    .await;
    let state = state_in(&prompt);
    assert!(!prompt.contains("QZ"), "{prompt}");
    for (index, before) in ["", "To send: "].into_iter().enumerate() {
        let excerpt = state["observations"][index]["excerpt"].as_str().unwrap();
        assert!(
            excerpt.starts_with(&format!("{before}[REDACTED_SECRET]")),
            "{excerpt}"
        );
    }
}

/// A yes to the schedule is for every run of it, so its check looks at the
/// file the person allowed when an agent held to less starts the run, as the
/// script and the agent do. A file nobody allowed stays out of sight.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_reads_what_its_schedule_was_allowed_whoever_starts_it() {
    use swage_protocol::client::permission::PermissionPreset;
    use swage_protocol::client::question::{
        LocationAccess, QuestionSubject, RememberedAnswer, RememberedFor,
    };
    use swage_storage::ApprovalStore;

    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().canonicalize().unwrap();
    for name in ["post", "private"] {
        std::fs::create_dir(root.join(name)).unwrap();
        std::fs::write(root.join(name).join("new.txt"), format!("{name} has news")).unwrap();
    }
    let fixture = fixture(0, |config| {
        config.providers.entries.insert(
            "mock".into(),
            swage_config::ProviderEndpointConfig::default(),
        );
        config.models.entries.insert(
            "small".into(),
            swage_config::ModelEndpointConfig {
                provider_id: "mock".into(),
                model_id: "small-model".into(),
                ..Default::default()
            },
        );
    })
    .await;
    let (state, storage) = (&fixture.state, &fixture.storage);
    let topic_id = storage.general_scope().await.unwrap().id;
    let new_session = |attachment| swage_storage::NewSession {
        active_workspace_attachment_id: attachment,
        agent_id: "gateway".into(),
        ..swage_storage::fixtures::new_session(topic_id)
    };
    let attachment = storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id,
            label: "folder".into(),
            path: root.display().to_string(),
            permissions: vec!["read".into()],
            is_trusted: true,
        })
        .await
        .unwrap();
    let session = swage_storage::SessionStore::create_session(
        storage.as_ref(),
        new_session(Some(attachment.id)),
    )
    .await
    .unwrap();
    let starter = swage_storage::SessionStore::create_session(storage.as_ref(), new_session(None))
        .await
        .unwrap();
    let schedule = create_schedule(
        state,
        wire::CreateScheduleRequest {
            gate: Some(GateConfig {
                model: "small".into(),
                criteria: None,
                observations: ["post/new.txt", "private/new.txt"]
                    .map(|path| GateObservation::File { path: path.into() })
                    .to_vec(),
            }),
            session: SessionPolicy::Continuation {
                session_id: session.id,
            },
            script: None,
            ..request("true", ScriptFollowUp::WakeAgent)
        },
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    let post = root.join("post");
    storage
        .remember_answer(
            RememberedAnswer {
                subject: QuestionSubject::Location {
                    path: post.display().to_string(),
                    access: LocationAccess::Read,
                },
                remembered_for: RememberedFor::Schedule {
                    schedule_id: schedule.id,
                },
                leaves_out: Vec::new(),
            },
            None,
        )
        .await
        .unwrap();
    let checker = Arc::new(Checker {
        replies: Mutex::new([Some(r#"{"decision":"skip","reasoning":"nothing to do"}"#)].into()),
        asked: Mutex::default(),
        storage: Arc::clone(storage),
        unseen: Mutex::default(),
    });
    state.replace_provider(Arc::clone(&checker) as _);

    let caller = crate::config_change::AgentCaller {
        tool: "schedule",
        session_id: starter.id,
        agent_id: "gateway".into(),
        turn_id: None,
        access: Some(Arc::new(crate::turn::TurnAccess::for_tests(
            state,
            starter.id,
            PermissionPreset::Workspace,
        ))),
        reply_control: None,
    };
    let run = fire_now(state, schedule.id, caller.into())
        .await
        .unwrap()
        .ended()
        .await
        .unwrap();
    assert_eq!(run.state, ScheduleRunState::Skipped, "{run:?}");
    let asked = checker.asked.lock().unwrap();
    assert!(asked[0].contains("post has news"), "{}", asked[0]);
    assert!(!asked[0].contains("private has news"), "{}", asked[0]);
}
