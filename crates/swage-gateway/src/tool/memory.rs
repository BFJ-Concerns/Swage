//! The two memory tools: `memory_read`, offered to every session, and
//! `memory_write`, held by the platform's curator alone.
//!
//! Both resolve the calling session's scope on the gateway host and address
//! entries by the reference the index spells (`general/people/alice`,
//! `topic/conventions`). A conversing agent reads what the curator recorded;
//! it is never offered a way to write, so the write tool declares its holder
//! and the per-turn dispatcher withholds it from every other agent.

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_tool::context::ToolContext;

use crate::memory::{
    MEMORY_CURATOR_AGENT_ID, MemoryReference, read_entry, scope_location_for, write_entry,
};
use crate::tool::Tool;

fn invalid(tool: &str, message: impl Into<String>) -> ToolError {
    ToolError::InvalidParameters {
        name: tool.to_owned(),
        message: message.into(),
    }
}

fn failed(tool: &str, message: impl std::fmt::Display) -> ToolError {
    ToolError::ExecutionFailed {
        name: tool.to_owned(),
        message: message.to_string(),
    }
}

fn required_str<'a>(tool: &str, params: &'a Value, key: &str) -> Result<&'a str, ToolError> {
    params[key]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| invalid(tool, format!("Missing required argument: {key}")))
}

/// The calling session's scope and the config root the store lives under.
async fn session_memory_scope(
    tool: &str,
    ctx: &dyn ToolContext,
) -> Result<(std::path::PathBuf, swage_core::ScopeLocation), ToolError> {
    let state = super::require_gateway_state(
        ctx,
        tool,
        format!("{tool} runs on the gateway host, inside a session"),
    )?;
    let (_, scope, _) = super::knowledge::session_topic(tool, state, ctx).await?;
    Ok((state.config_root.clone(), scope))
}

// ---------------------------------------------------------------------------
// memory_read
// ---------------------------------------------------------------------------

/// The read tool's name, as the standing memory text names it and the
/// context assembly asks after it.
pub(crate) const MEMORY_READ_TOOL: &str = "memory_read";
pub(crate) const MEMORY_WRITE_TOOL: &str = "memory_write";

pub struct MemoryReadTool;

#[async_trait]
impl Tool for MemoryReadTool {
    fn effect(&self, _params: &Value) -> swage_tool::session_policy::CallEffect {
        swage_tool::session_policy::CallEffect::Observe
    }

    fn name(&self) -> &str {
        MEMORY_READ_TOOL
    }

    fn description(&self) -> &str {
        "Read one entry of the operator's memory and return its one-sentence summary and \
         its body as they are recorded, with the entry's `revision`: a code that stands for \
         exactly that summary and body. Two reads that return the same revision returned \
         the same text, and a tool that replaces an entry whole takes the revision to show \
         which text its replacement was built from. An entry is named by its reference: \
         `general/<entry>` for what the operator has stated about themselves, \
         `topic/<entry>` for what they have stated about this session's topic. References \
         come from the memory index in your context, or from a notice in the conversation \
         that an entry changed. A reference with no entry behind it fails saying so, and a \
         `topic/` reference fails in a session that has no topic. Reading changes nothing."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "reference": {
                    "type": "string",
                    "description": "The entry's reference, copied as the index or the notice gives it."
                }
            },
            "required": ["reference"]
        })
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let tool = self.name();
        let reference = MemoryReference::parse(required_str(tool, &params, "reference")?)
            .map_err(|error| invalid(tool, error.to_string()))?;
        let (root, session_scope) = session_memory_scope(tool, ctx).await?;
        let location = scope_location_for(&reference, &session_scope)
            .map_err(|error| invalid(tool, error.to_string()))?;
        match read_entry(&root, &location, &reference).await {
            Ok(Some(entry)) => Ok(json!({
                "reference": reference.to_string(),
                "summary": entry.summary,
                "body": entry.body,
            })),
            Ok(None) => Err(failed(
                tool,
                format!("no memory entry is recorded at '{reference}'"),
            )),
            Err(error) => Err(failed(tool, error)),
        }
    }
}

// ---------------------------------------------------------------------------
// memory_write
// ---------------------------------------------------------------------------

mod revision;

pub struct MemoryWriteTool;

#[async_trait]
impl Tool for MemoryWriteTool {
    fn name(&self) -> &str {
        MEMORY_WRITE_TOOL
    }

    fn description(&self) -> &str {
        "Write one entry of the operator's memory, whole: its reference, its one-sentence \
         summary and its body. A reference that already has an entry has that entry's \
         summary and body replaced entirely, and nothing of the old text remains unless it \
         is written again; a new reference opens a new entry. `general/<entry>` is memory \
         about the operator, and `topic/<entry>` is memory about this session's topic, which \
         a session with no topic cannot write. Memory is also changed from outside this \
         session, so a write that replaces an entry gives `revision`, the code `memory_read` \
         returned with the summary and body the new text was built from, and the entry is \
         replaced only while it still holds exactly that summary and body. Where the entry \
         has been changed or deleted since, or an entry is recorded and no revision is \
         given, the call fails saying which and nothing is changed. After a change, or for \
         an entry you have not read, read the reference with `memory_read`, then in a later \
         response write the entry whole from what that read returned, with your own change \
         made to it and that read's revision. The write waits for a later response because \
         one sent beside the read is composed without what the read returns. After a \
         deletion, write without a revision only what a new entry there should hold. \
         Returns the reference, the entry's revision as the write left it, which is the one \
         to give if you write the same entry again, and the body's size in bytes. The \
         memory index every session reads shows each entry's reference and summary, and \
         every write is recorded."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "reference": {
                    "type": "string",
                    "description": "The entry's reference: `general/<entry>` or `topic/<entry>`, where `<entry>` is one or more segments joined by `/`, each of letters, digits, hyphens and underscores."
                },
                "summary": {
                    "type": "string",
                    "description": "One sentence, on a single line, saying what the entry covers. It is all the index shows of the entry, so it has to be enough to pick the entry out by."
                },
                "body": {
                    "type": "string",
                    "description": "The entry's whole body as it should now read."
                },
                "revision": {
                    "type": "string",
                    "description": "Which text of the entry this write replaces: the revision copied exactly from the latest result that showed you the entry, either the `memory_read` this write was built from or your own `memory_write` to this reference since. Required to replace an entry. Leave it out to open a new entry."
                }
            },
            "required": ["reference", "summary", "body"]
        })
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    fn platform_holder(&self) -> Option<&'static str> {
        Some(MEMORY_CURATOR_AGENT_ID)
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let tool = self.name();
        let reference = MemoryReference::parse(required_str(tool, &params, "reference")?)
            .map_err(|error| invalid(tool, error.to_string()))?;
        let summary = required_str(tool, &params, "summary")?;
        let body = required_str(tool, &params, "body")?;
        if summary.contains('\n') {
            return Err(invalid(tool, "summary must be a single line"));
        }
        let (root, session_scope) = session_memory_scope(tool, ctx).await?;
        let location = scope_location_for(&reference, &session_scope)
            .map_err(|error| invalid(tool, error.to_string()))?;
        write_entry(&root, &location, &reference, summary, body)
            .await
            .map_err(|error| failed(tool, error))?;
        // Every page change is in the unified record: which page, from which
        // session, by which agent. A write that cannot be recorded is a loud
        // failure, not a silent one — the page stands and the result says so.
        let state =
            super::require_gateway_state(ctx, tool, "memory_write runs on the gateway host")?;
        let session_id = ctx.session_id().parse::<uuid::Uuid>().ok();
        state
            .storage
            .create_audit_event(swage_storage::NewAuditEvent {
                id: uuid::Uuid::new_v4().to_string(),
                session_id,
                entity_kind: "memory_entry".into(),
                entity_id: reference.to_string(),
                event_kind: "memory_entry_written".into(),
                summary: format!("memory entry {reference} written"),
                metadata: json!({
                    "reference": reference.to_string(),
                    "scope": reference.scope.label(),
                    "summary": summary,
                    "bytes": body.len(),
                    "agent_id": ctx.agent_id(),
                }),
            })
            .await
            .map_err(|error| {
                failed(
                    tool,
                    format!("the entry was written but its record could not be: {error}"),
                )
            })?;
        Ok(json!({
            "reference": reference.to_string(),
            "recorded": true,
            "bytes": body.len(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tempfile::TempDir;

    use swage_provider::LlmProvider;
    use swage_storage::store::Storage;
    use swage_storage::{
        NewSession, NewTopic, SessionOrigin, SessionStore, SqliteStorage, TopicStore,
    };
    use swage_tool::context::MockToolContext;
    use tokio::sync::mpsc;

    use crate::state::AppState;
    use crate::test_support::MockProvider;
    use crate::tool_executor::GatewayToolContext;

    use super::*;

    /// A real session and scope row under a temporary config root.
    async fn ctx_for_scope(dir: &TempDir, named_topic: bool) -> GatewayToolContext {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = if named_topic {
            storage
                .create(NewTopic {
                    name: "My topic".into(),
                    slug: "my-topic".into(),
                })
                .await
                .unwrap()
        } else {
            storage.general_scope().await.unwrap()
        };
        let session = storage
            .create_session(NewSession {
                topic_id: topic.id,
                agent_id: "test-agent".into(),
                origin: SessionOrigin::Direct,
                metadata: None,
                active_workspace_attachment_id: None,
            })
            .await
            .unwrap();
        let provider = Arc::new(MockProvider::new(vec![]));
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            provider as Arc<dyn LlmProvider>,
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            dir.path().to_path_buf(),
        );
        let scratch = dir.path().join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let base = MockToolContext {
            agent_id: "test-agent".into(),
            session_id: session.id.to_string(),
            working_directory: scratch,
            allowed_paths: vec![],
            user_info: None,
            call_id: None,
            turn_id: None,
        };
        let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
        GatewayToolContext::new(&base, ws_tx, storage as Arc<dyn Storage>)
            .with_app_state(Some(state))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_written_entry_is_read_back_by_its_reference_in_either_scope() {
        let dir = TempDir::new().unwrap();
        let ctx = ctx_for_scope(&dir, true).await;

        let written = MemoryWriteTool
            .execute(
                json!({
                    "reference": "topic/conventions",
                    "summary": "This topic uses metric units only.",
                    "body": "Metric only (conversation 2026-10-04)."
                }),
                &ctx,
            )
            .await
            .expect("write");
        assert_eq!(written["recorded"], true);
        assert!(
            dir.path()
                .join("topics/my-topic/memory/conventions.md")
                .exists(),
            "topic memory lives under the topic's data directory"
        );

        MemoryWriteTool
            .execute(
                json!({
                    "reference": "general/people/alice",
                    "summary": "Alice is the operator's sister.",
                    "body": "Alice lives in Leeds (conversation 2026-10-04)."
                }),
                &ctx,
            )
            .await
            .expect("write general");

        let read = MemoryReadTool
            .execute(json!({ "reference": "topic/conventions" }), &ctx)
            .await
            .expect("read");
        assert_eq!(read["summary"], "This topic uses metric units only.");
        assert_eq!(read["body"], "Metric only (conversation 2026-10-04).");
        let read = MemoryReadTool
            .execute(json!({ "reference": "general/people/alice" }), &ctx)
            .await
            .expect("read general");
        assert_eq!(read["reference"], "general/people/alice");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_without_a_topic_has_no_topic_memory_to_read_or_write() {
        let dir = TempDir::new().unwrap();
        let ctx = ctx_for_scope(&dir, false).await;
        let error = MemoryReadTool
            .execute(json!({ "reference": "topic/conventions" }), &ctx)
            .await
            .expect_err("refused");
        assert!(
            matches!(error, ToolError::InvalidParameters { ref message, .. } if message.contains("no topic"))
        );
        let error = MemoryWriteTool
            .execute(
                json!({ "reference": "topic/x", "summary": "s", "body": "b" }),
                &ctx,
            )
            .await
            .expect_err("refused");
        assert!(matches!(error, ToolError::InvalidParameters { .. }));
        assert!(
            !dir.path().join("general/memory").exists(),
            "nothing was written"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unrecorded_reference_and_a_malformed_one_are_refused_distinctly() {
        let dir = TempDir::new().unwrap();
        let ctx = ctx_for_scope(&dir, true).await;
        let missing = MemoryReadTool
            .execute(json!({ "reference": "general/people/nobody" }), &ctx)
            .await
            .expect_err("missing");
        assert!(
            matches!(missing, ToolError::ExecutionFailed { ref message, .. } if message.contains("no memory entry"))
        );
        for bad in ["people/alice", "general/../x", "general/a b"] {
            let error = MemoryReadTool
                .execute(json!({ "reference": bad }), &ctx)
                .await
                .expect_err(bad);
            assert!(
                matches!(error, ToolError::InvalidParameters { .. }),
                "{bad}"
            );
        }
        let error = MemoryWriteTool
            .execute(
                json!({ "reference": "general/x", "summary": "two\nlines", "body": "b" }),
                &ctx,
            )
            .await
            .expect_err("multi-line summary");
        assert!(matches!(error, ToolError::InvalidParameters { .. }));
    }

    #[test]
    fn only_the_curator_holds_the_write_tool() {
        assert_eq!(
            MemoryWriteTool.platform_holder(),
            Some(MEMORY_CURATOR_AGENT_ID)
        );
        assert_eq!(MemoryReadTool.platform_holder(), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn both_tools_refuse_to_run_outside_the_host() {
        let base = MockToolContext {
            agent_id: "test-agent".into(),
            session_id: uuid::Uuid::new_v4().to_string(),
            working_directory: std::env::temp_dir(),
            allowed_paths: vec![],
            user_info: None,
            call_id: None,
            turn_id: None,
        };
        assert!(
            MemoryReadTool
                .execute(json!({ "reference": "general/profile" }), &base)
                .await
                .is_err()
        );
        assert!(
            MemoryWriteTool
                .execute(
                    json!({ "reference": "general/profile", "summary": "s", "body": "b" }),
                    &base
                )
                .await
                .is_err()
        );
    }
}
