//! ToolContext implementation for the agent runtime.
//!
//! Provides tools with agent identity, session context, and filesystem
//! constraints during execution.

use std::path::{Path, PathBuf};

use swage_tool::context::{ToolContext, UserInfo};
use uuid::Uuid;

/// A tool call's stored record, as the place its admission writes what the
/// call is handed over as (`swage_tool::admission`).
pub struct ToolCallHandoverRecord {
    pub storage: std::sync::Arc<dyn swage_storage::Storage>,
    pub record_id: Uuid,
}

#[async_trait::async_trait]
impl swage_tool::admission::HandoverRecord for ToolCallHandoverRecord {
    async fn write(&self, admitted: Option<swage_protocol::client::conversation::ToolInvocation>) {
        if let Err(error) = self
            .storage
            .record_tool_call_handover(self.record_id, admitted)
            .await
        {
            tracing::warn!(%error, record_id = %self.record_id, "could not record what a call was handed over as");
        }
    }
}

/// The admission of the call raised as `tool` with `arguments` under the
/// stored record `record_id`, which takes what the call is handed over as.
pub fn recorded_admission(
    storage: std::sync::Arc<dyn swage_storage::Storage>,
    record_id: Uuid,
    tool: &str,
    arguments: &serde_json::Value,
) -> swage_tool::admission::Admission {
    swage_tool::admission::Admission::recorded(
        tool,
        arguments,
        std::sync::Arc::new(ToolCallHandoverRecord { storage, record_id }),
    )
}

/// Immutable execution metadata for a single turn.
#[derive(Debug, Clone, Copy)]
pub struct TurnExecutionContext {
    pub session_id: Uuid,
    pub thread_id: Uuid,
    pub turn_id: Uuid,
    pub topic_id: Option<Uuid>,
}

/// Context for tool execution within an agent turn.
///
/// Constructed by the agent when dispatching tools, populated from the
/// agent's config and active session state.
#[derive(Clone)]
pub struct AgentToolContext {
    pub questions: Option<std::sync::Arc<dyn swage_tool::question::AskQuestion>>,
    /// Exact durable row for this invocation, independent of provider call IDs.
    pub tool_call_record_id: Option<Uuid>,
    pub execution_started: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// What the dispatcher handed to execution for this context's call.
    /// Clones of the context share it, so the dispatch that follows an
    /// approval reports into the admission the call is settled from.
    pub admission: swage_tool::admission::Admission,
    pub agent_id: String,
    pub session_id: String,
    pub thread_id: Option<Uuid>,
    pub working_directory: PathBuf,
    pub allowed_paths: Vec<PathBuf>,
    /// Writable runtime storage for tool-output artefacts, separate from workspaces.
    pub tool_output_directory: Option<PathBuf>,
    pub user_info: Option<UserInfo>,
    /// The LLM's call_id for the current tool invocation.
    pub call_id: Option<String>,
    /// The turn_id for the currently executing turn.
    pub turn_id: Option<uuid::Uuid>,
    /// The roots the turn's calls were granted beyond their configured
    /// paths, shared with the turn that reads its tool-result images
    /// through them.
    pub granted_roots: std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>>,
}

impl AgentToolContext {
    /// Create a new context from agent identity, session, and working directory.
    ///
    /// Starts with no path restrictions, no user info, and no turn/call context.
    /// Callers set turn-specific fields via the builder methods.
    pub fn new(
        agent_id: impl Into<String>,
        session_id: impl Into<String>,
        working_directory: impl Into<PathBuf>,
    ) -> Self {
        Self {
            questions: None,
            tool_call_record_id: None,
            execution_started: Default::default(),
            admission: Default::default(),
            agent_id: agent_id.into(),
            session_id: session_id.into(),
            thread_id: None,
            working_directory: working_directory.into(),
            allowed_paths: Vec::new(),
            tool_output_directory: None,
            user_info: None,
            call_id: None,
            turn_id: None,
            granted_roots: Default::default(),
        }
    }

    /// Set the call_id for the current tool invocation.
    pub fn with_call_id(mut self, call_id: impl Into<String>) -> Self {
        self.call_id = Some(call_id.into());
        self
    }

    /// Set the turn_id for the currently executing turn.
    pub fn with_turn_id(mut self, turn_id: uuid::Uuid) -> Self {
        self.turn_id = Some(turn_id);
        self
    }

    /// Set the thread_id for the current turn.
    pub fn with_thread_id(mut self, thread_id: Uuid) -> Self {
        self.thread_id = Some(thread_id);
        self
    }
}

/// Add to `granted` each of `roots` that neither `configured` nor `granted`
/// already holds.
pub(crate) fn grant_roots_beyond(
    granted: &std::sync::Mutex<Vec<PathBuf>>,
    configured: &[PathBuf],
    roots: &[PathBuf],
) {
    let Ok(mut granted) = granted.lock() else {
        return;
    };
    for root in roots {
        if !configured.contains(root) && !granted.contains(root) {
            granted.push(root.clone());
        }
    }
}

impl ToolContext for AgentToolContext {
    fn questions(&self) -> Option<std::sync::Arc<dyn swage_tool::question::AskQuestion>> {
        self.questions.clone()
    }

    fn call_admission(&self) -> Option<&swage_tool::admission::Admission> {
        Some(&self.admission)
    }

    fn mark_execution_started(&self) {
        self.execution_started
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn grant_roots(&self, roots: &[PathBuf]) {
        grant_roots_beyond(&self.granted_roots, &self.allowed_paths, roots);
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn agent_id(&self) -> &str {
        &self.agent_id
    }

    fn session_id(&self) -> &str {
        &self.session_id
    }

    fn working_directory(&self) -> &Path {
        &self.working_directory
    }

    fn allowed_paths(&self) -> &[PathBuf] {
        &self.allowed_paths
    }

    fn tool_output_directory(&self) -> Option<&std::path::Path> {
        self.tool_output_directory.as_deref()
    }

    fn user_info(&self) -> Option<&UserInfo> {
        self.user_info.as_ref()
    }

    fn call_id(&self) -> Option<&str> {
        self.call_id.as_deref()
    }

    fn turn_id(&self) -> Option<uuid::Uuid> {
        self.turn_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    // -----------------------------------------------------------------------
    // Constructor
    // -----------------------------------------------------------------------

    #[test]
    fn new_sets_identity_fields() {
        let ctx = AgentToolContext::new("agent-1", "session-abc", "/tmp/work");
        assert_eq!(ctx.agent_id, "agent-1");
        assert_eq!(ctx.session_id, "session-abc");
        assert_eq!(ctx.working_directory, PathBuf::from("/tmp/work"));
    }

    #[test]
    fn new_defaults_to_empty_allowed_paths() {
        let ctx = AgentToolContext::new("a", "s", "/w");
        assert!(ctx.allowed_paths.is_empty());
    }

    #[test]
    fn roots_granted_through_a_clone_reach_the_turn_once_each() {
        let ctx = AgentToolContext {
            allowed_paths: vec![PathBuf::from("/work")],
            ..AgentToolContext::new("a", "s", "/w")
        };
        let call: &dyn ToolContext = &ctx.clone();
        call.grant_roots(&["/work".into(), "/attached".into()]);
        call.grant_roots(&["/attached".into()]);
        assert_eq!(
            *ctx.granted_roots.lock().unwrap(),
            [PathBuf::from("/attached")]
        );
    }

    #[test]
    fn new_defaults_to_no_user_info() {
        let ctx = AgentToolContext::new("a", "s", "/w");
        assert!(ctx.user_info.is_none());
    }

    // -----------------------------------------------------------------------
    // ToolContext trait methods
    // -----------------------------------------------------------------------

    #[test]
    fn trait_agent_id() {
        let ctx = AgentToolContext::new("swage-default", "sess-1", "/home");
        let tc: &dyn ToolContext = &ctx;
        assert_eq!(tc.agent_id(), "swage-default");
    }

    #[test]
    fn trait_session_id() {
        let ctx = AgentToolContext::new("a", "sess-42", "/home");
        let tc: &dyn ToolContext = &ctx;
        assert_eq!(tc.session_id(), "sess-42");
    }

    #[test]
    fn trait_working_directory() {
        let ctx = AgentToolContext::new("a", "s", "/topic/root");
        let tc: &dyn ToolContext = &ctx;
        assert_eq!(tc.working_directory(), Path::new("/topic/root"));
    }

    #[test]
    fn trait_allowed_paths_empty() {
        let ctx = AgentToolContext::new("a", "s", "/w");
        let tc: &dyn ToolContext = &ctx;
        assert!(tc.allowed_paths().is_empty());
    }

    #[test]
    fn trait_allowed_paths_populated() {
        let mut ctx = AgentToolContext::new("a", "s", "/w");
        ctx.allowed_paths = vec![PathBuf::from("/data"), PathBuf::from("/config")];
        let tc: &dyn ToolContext = &ctx;
        assert_eq!(tc.allowed_paths().len(), 2);
        assert_eq!(tc.allowed_paths()[0], Path::new("/data"));
        assert_eq!(tc.allowed_paths()[1], Path::new("/config"));
    }

    #[test]
    fn trait_user_info_none() {
        let ctx = AgentToolContext::new("a", "s", "/w");
        let tc: &dyn ToolContext = &ctx;
        assert!(tc.user_info().is_none());
    }

    #[test]
    fn trait_user_info_some() {
        let mut ctx = AgentToolContext::new("a", "s", "/w");
        ctx.user_info = Some(UserInfo {
            id: "user-7".into(),
            name: "Test User".into(),
            metadata: HashMap::new(),
        });
        let tc: &dyn ToolContext = &ctx;
        let info = tc.user_info().expect("should have user info");
        assert_eq!(info.id, "user-7");
        assert_eq!(info.name, "Test User");
        assert!(info.metadata.is_empty());
    }
}
