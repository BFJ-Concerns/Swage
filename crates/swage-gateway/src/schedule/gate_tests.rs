//! What a schedule's gate is shown of the files it looks at, up to the
//! request its model is sent.

use std::pin::Pin;
use std::sync::Mutex;

use swage_core::{
    CompletionResponse, ProviderError, ToolCompletionRequest, ToolCompletionResponse,
};
use swage_protocol::client::{
    permission::PermissionPreset, question::LocationAccess, resource::Resource,
};
use swage_provider::LlmProvider;
use swage_storage::{AuditStore, GateObservation, SqliteStorage, TopicStore};
use swage_tool::run_access::RunAccess;

use super::*;
use crate::service::{CreateWorkspaceAttachmentRequest, WorkspaceAttachmentService};

/// A gate's model that keeps what it was shown and never wakes the agent.
#[derive(Default)]
struct Skips {
    shown: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl LlmProvider for Skips {
    fn model_id(&self) -> &str {
        "small"
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        let shown = format!("{:?}", request.messages);
        self.shown.lock().unwrap().push(shown);
        Ok(CompletionResponse {
            content: r#"{"decision": "skip", "reasoning": "nothing new"}"#.into(),
            input_tokens: 0,
            output_tokens: 0,
            usage_reported: false,
            finish_reason: swage_core::FinishReason::Stop,
            provider_stop_reason: None,
            cost: None,
            model: None,
        })
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unimplemented!("a gate calls no tool")
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>> {
        unimplemented!("a gate answers whole")
    }
}

/// A folder of the topic's is the schedule's to read, and an agent that was
/// not given it learns nothing of what is in it by having a gate look.
#[tokio::test(flavor = "multi_thread")]
async fn a_gate_reads_no_file_that_whoever_handed_on_the_schedule_could_not() {
    let home = tempfile::tempdir().unwrap();
    let letters = tempfile::tempdir().unwrap();
    std::fs::write(letters.path().join("inbox"), "a letter from home").unwrap();
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    config.providers.entries.insert(
        "small-provider".into(),
        swage_config::ProviderEndpointConfig::default(),
    );
    config.models.entries.insert(
        "small".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "small-provider".into(),
            model_id: "small".into(),
            ..Default::default()
        },
    );
    config.models.default = "small".into();
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let model = Arc::new(Skips::default());
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&model) as Arc<dyn LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all(Vec::new()),
        None,
        home.path().to_path_buf(),
    );
    let topic_id = storage.general_scope().await.unwrap().id;
    WorkspaceAttachmentService::from_state(state.clone())
        .attach_workspace(
            topic_id,
            CreateWorkspaceAttachmentRequest {
                path: letters.path().display().to_string(),
                label: None,
                set_as_default: true,
                active_session_id: None,
                permissions: vec!["read".into(), "write".into()],
            },
        )
        .await
        .unwrap();
    let place = letters.path().canonicalize().unwrap();
    let sent_by = |preset, held: Option<LocationAccess>| {
        Limits::of(RunAccess {
            preset,
            held: held
                .map(|access| Resource::folder(place.display().to_string(), access))
                .into_iter()
                .collect(),
            ..RunAccess::default()
        })
    };

    let strict = PermissionPreset::Workspace;
    for (limits, reads) in [
        (Limits::NONE, true),
        (sent_by(strict, Some(LocationAccess::Read)), true),
        (sent_by(strict, None), false),
        (sent_by(PermissionPreset::TakesWhatItNeeds, None), true),
    ] {
        let request = wire::CreateScheduleRequest {
            message: "Answer the letters.".into(),
            spec: wire::ScheduleSpec::Interval {
                every: "every 5 minutes".into(),
            },
            session: SessionPolicy::Fresh {
                topic_id: Some(topic_id),
                agent_id: "gateway".into(),
            },
            routing: None,
            gate: Some(GateConfig {
                model: "small".into(),
                criteria: Some("There is a letter.".into()),
                observations: vec![GateObservation::File {
                    path: "inbox".into(),
                }],
            }),
            script: None,
        };
        let schedule = create_schedule_change(
            &state,
            request,
            ScheduleCreator::User,
            "schedule",
            None,
            limits,
        )
        .await
        .map_err(GatewayError::from)
        .unwrap();
        let run = trigger_schedule(&state, schedule.id).await.unwrap().run;
        assert_eq!(run.state, ScheduleRunState::Skipped, "{run:?}");
        let shown = model.shown.lock().unwrap().pop().unwrap();
        assert_eq!(shown.contains("a letter from home"), reads, "{shown}");
        // Once in what the statuses mean, and once more as the file's own.
        let unobservable = shown.matches("unobservable").count();
        assert_eq!(unobservable, if reads { 1 } else { 2 }, "{shown}");
        let told_why = shown.contains("this schedule may not read the file");
        assert_eq!(told_why, !reads, "{shown}");
        let refused: Vec<_> = storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                entity_kind: Some("schedule_run".into()),
                event_kind: Some("resource_decided".into()),
                limit: 100,
                ..Default::default()
            })
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.entity_id == run.id.to_string())
            .map(|event| {
                (
                    event.metadata["resource"].clone(),
                    event.metadata["because"].clone(),
                )
            })
            .collect();
        let expected = (!reads).then(|| {
            let name = format!("folder.read:{}", place.join("inbox").display());
            (name.into(), "nobody_to_ask".into())
        });
        assert_eq!(refused, expected.into_iter().collect::<Vec<_>>());
    }
}
