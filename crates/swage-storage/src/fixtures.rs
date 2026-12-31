//! Override-friendly constructors for the store's input and record types,
//! for tests in this crate and its dependants.
//!
//! Each constructor returns a complete, valid value with neutral defaults; a
//! test overrides only the fields it is about, through struct update syntax:
//!
//! ```ignore
//! let input = NewSession {
//!     agent_id: "reviewer".into(),
//!     ..new_session(topic_id)
//! };
//! ```
//!
//! The rule this buys: adding a column touches the type, the store, and this
//! module — never every test that happens to spell the type. A test about a
//! field keeps spelling that field; a test about something else never does.
//!
//! Arguments are the fields with no neutral default — an owning id the
//! caller must already hold. Everything else defaults here, and a default
//! is neutral: the value a caller who does not care about the field would
//! pick, never one that steers a query or a rendering.
//!
//! Exposed to dependants through the `test-fixtures` feature, which only a
//! `[dev-dependencies]` entry enables — the module never reaches a
//! production build.

use chrono::Utc;
use uuid::Uuid;

use swage_core::Role;

use crate::model::{
    AppendMessage, Message, MessageHistory, MessageOrigin, NewMessage, NewModelCall, NewSession,
    NewWorkflowRun, Session, SessionOrigin,
};

/// The agent id a fixture session runs under when the test does not say.
pub const FIXTURE_AGENT_ID: &str = "gateway";

/// A direct session under `topic_id`, owned by [`FIXTURE_AGENT_ID`], with
/// no metadata and no active workspace attachment.
pub fn new_session(topic_id: Uuid) -> NewSession {
    NewSession {
        topic_id,
        agent_id: FIXTURE_AGENT_ID.to_string(),
        origin: SessionOrigin::Direct,
        metadata: None,
        active_workspace_attachment_id: None,
    }
}

/// What is kept of a model call on `model` that ended as `outcome`, with
/// nothing else known of it: no turn, no purpose named, and a provider
/// that reported neither usage, nor its cache, nor a cost.
pub fn new_model_call(model: &str, outcome: &str) -> NewModelCall {
    NewModelCall {
        sent: true,
        turn_id: None,
        purpose: None,
        model: model.to_owned(),
        outcome: outcome.to_owned(),
        input_tokens: None,
        output_tokens: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        cache_write_long_tokens: None,
        cache_verdict: None,
        cost_usd: None,
        duration_ms: None,
    }
}

/// A persisted-shaped session record under `topic_id`, as a store would
/// return it: fresh id, timestamps now, not archived, no selected model.
/// For mocks and projections that hold records without a store.
pub fn session(topic_id: Uuid) -> Session {
    let now = Utc::now();
    Session {
        id: Uuid::new_v4(),
        topic_id,
        agent_id: FIXTURE_AGENT_ID.to_string(),
        origin: SessionOrigin::Direct,
        dispatch_bounds: Default::default(),
        delegated_selection: None,
        metadata: None,
        selected_model_id: None,
        unmatched_model_choice: None,
        active_workspace_attachment_id: None,
        archived_at: None,
        permission_preset: None,
        ask_before_changes: false,
        created_at: now,
        updated_at: now,
    }
}

/// A text message to append. The store assigns its position.
pub fn append_message(thread_id: Uuid, role: Role, content: impl Into<String>) -> AppendMessage {
    AppendMessage {
        client_id: None,
        thread_id,
        turn_id: None,
        role,
        origin: message_origin(role),
        delivered: false,
        content: content.into(),
        attachments: Vec::new(),
        agent_id: FIXTURE_AGENT_ID.into(),
    }
}

/// A text message to insert at the given position.
pub fn new_message(
    thread_id: Uuid,
    role: Role,
    content: impl Into<String>,
    position: i32,
) -> NewMessage {
    NewMessage {
        thread_id,
        turn_id: None,
        role,
        origin: message_origin(role),
        delivered: false,
        content: content.into(),
        attachments: Vec::new(),
        position,
        agent_id: FIXTURE_AGENT_ID.into(),
    }
}

/// A text message record with a fresh identity, marked for history replay.
/// It carries no tool call id, so a `Role::Tool` record built here is dropped
/// when history is rebuilt; a replayed tool result needs its call's id set.
pub fn message(thread_id: Uuid, role: Role, content: impl Into<String>, position: i32) -> Message {
    Message {
        workflow_run_id: None,
        person_text: None,
        id: Uuid::new_v4(),
        client_id: None,
        thread_id,
        turn_id: None,
        role,
        origin: message_origin(role),
        delivered: false,
        history: MessageHistory::Replay,
        content: content.into(),
        attachments: Vec::new(),
        position,
        agent_id: FIXTURE_AGENT_ID.into(),
        tool_call_id: None,
        tool_name: None,
        created_at: Utc::now(),
    }
}

fn message_origin(role: Role) -> MessageOrigin {
    match role {
        Role::User => MessageOrigin::User,
        Role::Assistant => MessageOrigin::Assistant,
        Role::Tool => MessageOrigin::Tool,
        Role::System => MessageOrigin::Platform,
    }
}

/// A top-level, inline-source workflow run under `topic_id` with a unique
/// source hash, null args, an empty budget, and nothing bound or inherited.
pub fn new_workflow_run(topic_id: Uuid) -> NewWorkflowRun {
    NewWorkflowRun {
        models: Default::default(),
        topic_id,
        parent_run_id: None,
        parent_seq: None,
        dispatching_session_id: None,
        script_version_id: None,
        inline_workflow_id: None,
        inline_workflow_name: None,
        inline_workflow_version: None,
        carrying_skill: None,
        task: None,
        source: Some("return null".into()),
        source_hash: Uuid::new_v4().to_string(),
        args: serde_json::Value::Null,
        budget: serde_json::json!({}),
        engine_version: "test".into(),
        dispatch_bound_agent_ids: vec![],
        dispatch_bound_task_definition_ids: vec![],
        workflow_call_tools: None,
        inherited_worker_placement: None,
        limits_handed_on: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_override_keeps_every_other_default() {
        let topic_id = Uuid::new_v4();
        let input = NewSession {
            agent_id: "reviewer".into(),
            ..new_session(topic_id)
        };
        assert_eq!(input.agent_id, "reviewer");
        assert_eq!(input.topic_id, topic_id);
        assert_eq!(input.origin, SessionOrigin::Direct);
        assert!(input.metadata.is_none());
        assert!(input.active_workspace_attachment_id.is_none());
    }

    #[test]
    fn a_workflow_override_keeps_the_neutral_run_shape() {
        let topic_id = Uuid::new_v4();
        let run = NewWorkflowRun {
            task: Some("review".into()),
            ..new_workflow_run(topic_id)
        };
        assert_eq!(run.topic_id, topic_id);
        assert_eq!(run.task.as_deref(), Some("review"));
        assert!(run.parent_run_id.is_none());
        assert!(run.parent_seq.is_none());
        assert!(run.dispatching_session_id.is_none());
        assert!(run.script_version_id.is_none());
        assert!(run.inline_workflow_id.is_none());
        assert!(run.inline_workflow_name.is_none());
        assert!(run.inline_workflow_version.is_none());
        assert!(run.carrying_skill.is_none());
        assert!(run.workflow_call_tools.is_none());
        assert!(run.dispatch_bound_agent_ids.is_empty());
        assert!(run.dispatch_bound_task_definition_ids.is_empty());
        assert_eq!(run.args, serde_json::Value::Null);
        assert_eq!(run.budget, serde_json::json!({}));
        assert_eq!(run.source.as_deref(), Some("return null"));
        assert_eq!(
            Uuid::parse_str(&run.source_hash).unwrap().get_version_num(),
            4
        );
        assert_eq!(run.engine_version, "test");
        assert!(run.inherited_worker_placement.is_none());
    }

    #[test]
    fn a_session_record_override_keeps_the_neutral_record_shape() {
        let topic_id = Uuid::new_v4();
        let before = Utc::now();
        let record = Session {
            agent_id: "reviewer".into(),
            ..session(topic_id)
        };
        let after = Utc::now();
        assert!(!record.id.is_nil());
        assert_eq!(record.id.get_version_num(), 4);
        assert_eq!(record.topic_id, topic_id);
        assert_eq!(record.agent_id, "reviewer");
        assert_eq!(record.origin, SessionOrigin::Direct);
        assert!(record.metadata.is_none());
        assert!(record.selected_model_id.is_none());
        assert!(record.archived_at.is_none());
        assert!(record.active_workspace_attachment_id.is_none());
        assert_eq!(record.created_at, record.updated_at);
        assert!(record.created_at >= before);
        assert!(record.created_at <= after);
    }

    #[test]
    fn each_workflow_run_fixture_has_its_own_source_hash() {
        let topic_id = Uuid::new_v4();
        assert_ne!(
            new_workflow_run(topic_id).source_hash,
            new_workflow_run(topic_id).source_hash
        );
    }
}
