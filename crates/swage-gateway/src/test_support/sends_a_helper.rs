//! An agent that sends a helper off and ends its reply while the helper is
//! still at work.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use futures::{StreamExt, stream};
use swage_core::{
    ChatMessage, CompletionRequest, CompletionResponse, MessageKind, ProviderError, Role,
    StreamChunk, ToolCompletionRequest, ToolCompletionResponse,
};
use swage_provider::LlmProvider;
use swage_storage::{AgentMessageStore, NewAgentMessage};
use tokio::sync::Notify;
use uuid::Uuid;

/// Runs the agent and its helper, `agent-b`. The agent says how things stand
/// while the helper works, and answers for good once it has its result.
#[derive(Clone, Default)]
pub(crate) struct SendsAHelper {
    /// The agent has ended its reply.
    pub(crate) replied: Arc<Notify>,
    /// The helper is at work.
    pub(crate) helper_started: Arc<Notify>,
    /// Lets the helper finish.
    pub(crate) helper_may_finish: Arc<Notify>,
    /// Keeps the agent from ending the reply it sends a helper in.
    pub(crate) keeps_replying: Arc<AtomicBool>,
    /// The agent is in a reply it is kept from ending.
    pub(crate) still_replying: Arc<Notify>,
    /// Sends the helper with `completion_mode: "wait"` instead of detached.
    pub(crate) waits_for_helper: Arc<AtomicBool>,
}

impl SendsAHelper {
    pub(crate) const TASK: &str = "Measure the sample";
    pub(crate) const FOUND: &str = "32 millimetres";
    pub(crate) const MEANWHILE: &str = "A helper is measuring it.";
    pub(crate) const ANSWER: &str = "It fits, at 32 millimetres.";
}

/// Whether `request` is that of a helper given `task`.
pub(crate) fn was_given(request: &CompletionRequest, task: &str) -> bool {
    request
        .messages
        .iter()
        .any(|message| message.role() == Role::User && message.text_content().contains(task))
}

fn says(content: &str) -> Vec<StreamChunk> {
    vec![
        StreamChunk::Delta {
            content: content.into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]
}

#[async_trait]
impl LlmProvider for SendsAHelper {
    fn model_id(&self) -> &str {
        "mock-sends-a-helper"
    }

    async fn complete(&self, _: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        unimplemented!("streaming provider only")
    }

    async fn complete_with_tools(
        &self,
        _: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unimplemented!("streaming provider only")
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let text = request
            .messages
            .iter()
            .map(ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n\n");
        if was_given(&request, Self::TASK) {
            self.helper_started.notify_one();
            let finish = self.helper_may_finish.clone();
            return Box::pin(
                stream::once(async move {
                    finish.notified().await;
                    stream::iter(says(Self::FOUND))
                })
                .flatten(),
            );
        }
        if text.contains(Self::FOUND) {
            return Box::pin(stream::iter(says(Self::ANSWER)));
        }
        if request
            .messages
            .last()
            .is_some_and(|message| message.tool_replay().is_some())
        {
            if self.keeps_replying.load(Ordering::SeqCst) {
                self.still_replying.notify_one();
                return Box::pin(stream::pending());
            }
            self.replied.notify_one();
            return Box::pin(stream::iter(says(Self::MEANWHILE)));
        }
        let mut arguments = serde_json::json!({
            "target_agent": "agent-b",
            "task": Self::TASK,
        });
        if self.waits_for_helper.load(Ordering::SeqCst) {
            arguments["completion_mode"] = serde_json::json!("wait");
        }
        Box::pin(stream::iter(vec![
            StreamChunk::ToolUse {
                call_id: "send-a-helper".into(),
                name: "delegate".into(),
                arguments,
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]))
    }
}

/// Records that a helper named "gauge", sent off by the conversation `thread`
/// of `session`, has finished and `found` something.
pub(crate) async fn helper_finishes(
    storage: &swage_storage::SqliteStorage,
    session: Uuid,
    thread: Uuid,
    found: &str,
) -> swage_storage::AgentMessage {
    let message = |kind, correlation_id, payload| NewAgentMessage {
        topic_id: None,
        lifetime_secs: 86_400,
        sender_agent_id: "agent-b".into(),
        recipient_agent_id: "gateway".into(),
        kind,
        correlation_id,
        payload,
    };
    let task = message(
        MessageKind::Delegate,
        None,
        serde_json::json!({ "task": "Measure" }),
    );
    let task = storage.create_agent_message(task).await.unwrap();
    let result = serde_json::json!({
        "response": found,
        "child_name": "gauge",
        "parent_session_id": session,
        "parent_thread_id": thread,
    });
    storage
        .create_agent_message(message(MessageKind::Result, Some(task.id), result))
        .await
        .unwrap()
}

/// The tools an agent sends helpers with and waits for them by, as Swage runs
/// them for a program that keeps its own loop.
pub(crate) fn helper_tools(state: &crate::state::AppState) -> crate::tool::ToolDispatcher {
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    crate::tool::ToolDispatcher::allow_all(vec![
        Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn crate::tool::Tool>,
        Arc::new(crate::tool::delegate_control::DelegateWaitTool),
    ])
    .with_execution_strategy(Arc::new(
        crate::tool_executor::GatewayExecutionStrategy::new(
            None,
            events,
            None,
            Arc::new(crate::secret::SecretManager::new(state.storage.clone())),
            state.storage.clone(),
            Some(state.clone()),
        ),
    ))
}

/// Install a plugin kept in `folder` whose `script` provides a `turn_end`
/// hook, and attach that to every turn.
pub(crate) async fn attach_end_hook(
    state: &crate::state::AppState,
    folder: &std::path::Path,
    script: &str,
) {
    use swage_protocol::client::turn_graph::{
        HookAttachment, HookMode, HookPoint, StepFiller, TurnGraph,
    };
    let package = folder.join("slow-end-hook");
    std::fs::create_dir(&package).unwrap();
    std::fs::write(
        package.join("plugin.toml"),
        "name = \"slow-end-hook\"\nversion = \"1\"\ndescription = \"Takes its time over a child's end.\"\nscript = \"plugin.js\"\n[[provides.hooks]]\npoint = \"turn_end\"\nmode = \"observe\"\n[limits]\ncontinuous_execution_secs = 5\n",
    )
    .unwrap();
    std::fs::write(package.join("plugin.js"), script).unwrap();
    state.plugins.install(&package, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("slow-end-hook", None, true, None)
        .await
        .unwrap();
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    graph.hooks = vec![HookAttachment {
        plugin: "slow-end-hook".into(),
        point: HookPoint::TurnEnd,
        mode: HookMode::Observe,
        function: None,
        placed_by: None,
    }];
    state.turn_graph.propose(graph, None).await.unwrap();
}
