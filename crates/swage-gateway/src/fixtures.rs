//! Development-only gateway fixtures with owned filesystem state.

mod process_env;
pub use process_env::ProcessEnvGuard;

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use swage_config::{ResolvedConfig, model::RequireApprovalEntry};
use swage_core::{
    CompletionRequest, CompletionResponse, ProviderError, StreamChunk, ToolCompletionRequest,
    ToolCompletionResponse,
};
use swage_hook::HookRegistry;
use swage_protocol::client::permission::PermissionPreset;
use swage_provider::LlmProvider;
use swage_storage::{Storage, TopicStore};
use tokio::sync::mpsc;

use crate::{state::AppState, tool::ToolDispatcher};

/// A Workspace-preset configuration whose turns run in the sandbox, with
/// every permission checked and only the named tools requiring a call
/// approval. A turn whose sandbox cannot be built does not run without it
/// unasked: an attended turn asks whether to, and an unattended one fails.
pub fn sandboxed_config_with_approvals(
    require_approval: Vec<RequireApprovalEntry>,
) -> ResolvedConfig {
    let mut config = workspace_config_with_approvals(require_approval);
    config.sandbox.enabled = true;
    config.sandbox.allow_degraded_execution = false;
    config
}

/// A Workspace-preset configuration whose turns run without the sandbox,
/// with every permission checked and only the named tools requiring a call
/// approval.
pub fn unsandboxed_config_with_approvals(
    require_approval: Vec<RequireApprovalEntry>,
) -> ResolvedConfig {
    let mut config = workspace_config_with_approvals(require_approval);
    config.sandbox.enabled = false;
    config.sandbox.allow_degraded_execution = true;
    config
}

/// The permission posture both fixtures above share, stated whole so that a
/// change of a shipped default moves only the tests that are about it.
fn workspace_config_with_approvals(require_approval: Vec<RequireApprovalEntry>) -> ResolvedConfig {
    let mut config = ResolvedConfig {
        dangerously_skip_permissions: false,
        permission_preset: PermissionPreset::Workspace,
        ask_before_changes: false,
        ..Default::default()
    };
    config.runtime.tools.permissions.require_approval = require_approval;
    config
}

impl AppState {
    /// Retain an isolated root until the last clone of this state is dropped.
    pub fn for_test(
        storage: Arc<dyn Storage>,
        topic_store: Arc<dyn TopicStore>,
        provider: Arc<dyn LlmProvider>,
        config: ResolvedConfig,
        tool_dispatcher: ToolDispatcher,
        hook_registry: Option<Arc<HookRegistry>>,
    ) -> Self {
        let root = Arc::new(tempfile::tempdir().expect("temporary gateway root"));
        let mut state = Self::new_with_config_root(
            storage,
            topic_store,
            provider,
            config,
            tool_dispatcher,
            hook_registry,
            root.path().to_path_buf(),
        );
        state.test_root = Some(root);
        state
    }
}

/// Serves one receiver per streamed request so tests can hold a provider round
/// open until a gateway event or state transition has been observed.
pub struct ChannelProvider {
    model_id: &'static str,
    rounds: Mutex<VecDeque<mpsc::Receiver<StreamChunk>>>,
}

impl ChannelProvider {
    pub fn new(model_id: &'static str, rounds: Vec<mpsc::Receiver<StreamChunk>>) -> Self {
        Self {
            model_id,
            rounds: Mutex::new(rounds.into()),
        }
    }
}

#[async_trait]
impl LlmProvider for ChannelProvider {
    fn model_id(&self) -> &str {
        self.model_id
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        unreachable!("receiver-fed test provider supports streaming")
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("receiver-fed test provider supports streaming")
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let round = self
            .rounds
            .lock()
            .expect("provider rounds")
            .pop_front()
            .expect("missing receiver for provider round");
        Box::pin(futures::stream::unfold(round, |mut round| async {
            round.recv().await.map(|chunk| (chunk, round))
        }))
    }
}

pub(crate) async fn install_judge_plugin(
    state: &AppState,
    name: &str,
    decision: &str,
    alternative: bool,
) {
    let variant = if alternative {
        r#"variant_of = ["slot.judge"]"#
    } else {
        ""
    };
    let root = tempfile::tempdir().expect("create a temporary directory");
    let plugin = root.path().join(name);
    std::fs::create_dir(&plugin).expect("create the plugin folder");
    std::fs::write(
        plugin.join("plugin.toml"),
        format!(
            r#"
        name = "{name}"
        {variant}
        version = "1"
        description = "Review requests"
        grants = ["model"]
        script = "plugin.js"
        [[provides.slots]]
        name = "judge"
    "#
        ),
    )
    .expect("write the plugin manifest");
    std::fs::write(
        plugin.join("plugin.js"),
        format!(r#"swage.provide.slot("judge", async (request) => ({decision}));"#),
    )
    .expect("write the plugin script");
    state
        .plugins
        .install(&plugin, &[], None)
        .await
        .expect("install the plugin");
    state
        .plugins
        .set_enablement(name, None, true, None)
        .await
        .expect("enable the plugin");
}

/// Install and select an isolate whose handler evaluates the supplied
/// JavaScript expression for each request.
pub async fn install_judge(state: &AppState, decision: &str) {
    use swage_protocol::client::turn_graph::{RevisionActivation, StepFiller, TurnGraph, TurnSlot};
    install_judge_plugin(state, "request-review", decision, false).await;
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = if step.slot == TurnSlot::Judge {
            StepFiller::Plugin {
                name: "request-review".into(),
            }
        } else {
            StepFiller::Builtin
        };
    }
    state.turn_graph.load().await.expect("load the turn graph");
    let serving = state.turn_graph.active().revision;
    let revision = state
        .turn_graph
        .propose_replacing(graph, serving, None)
        .await
        .expect("select the plugin");
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{:?}",
        revision.failure
    );
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_core::ScopeLocation;

    async fn exercise_owned_root(state: crate::state::AppState) {
        let root = state.config_root.clone();
        assert!(
            root.is_dir(),
            "fixture root must exist before its first write"
        );
        let clone = state.clone();
        drop(state);
        assert!(root.is_dir(), "a state clone must retain its root");
        let reference = crate::memory::MemoryReference::parse("general/isolation").unwrap();
        crate::memory::write_entry(
            &clone.config_root,
            &ScopeLocation::General,
            &reference,
            "Fixture memory",
            "only in the retained root",
        )
        .await
        .unwrap();
        assert!(root.join("general/memory/isolation.md").is_file());
        assert!(
            crate::memory::read_entry(&clone.config_root, &ScopeLocation::General, &reference,)
                .await
                .unwrap()
                .is_some()
        );
        assert_ne!(root, swage_config::discovery::effective_root_path());
        drop(clone);
        assert!(
            !root.exists(),
            "last state clone must release its temporary root"
        );
    }

    #[tokio::test]
    async fn default_gateway_fixture_owns_memory_until_last_clone() {
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        exercise_owned_root(crate::test_support::state(storage)).await;
    }

    #[tokio::test]
    async fn default_turn_fixture_owns_memory_until_last_clone() {
        let (state, _) = crate::test_support::make_state_with_session(vec![]).await;
        exercise_owned_root(state).await;
    }
}
