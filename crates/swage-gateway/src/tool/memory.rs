//! The memory tools.
//!
//! `memory_read` is offered to every session. `memory_write` replaces an
//! entry whole and is held by the platform's curator alone, the ordinary way
//! memory is written. `memory_save`, `memory_edit` and `memory_delete` are
//! for the agent a person is talking to, for the times it means to change
//! memory itself: each changes only what its call names — a save adds and
//! keeps what was there, an edit replaces one quoted passage, a delete takes
//! one entry — so a call made in the middle of other work cannot lose what
//! it did not mention. They declare themselves a person's conversation's
//! alone (`Tool::serves`): memory holds what the operator
//! stated, and a delegated child, a workflow worker or a scheduled run
//! hears a brief, never the operator.
//!
//! All five resolve the calling session's scope on the gateway host and
//! address entries by the reference the index spells
//! (`general/people/alice`, `topic/conventions`). Every change goes into the
//! unified record through [`record_entry_change`], and what a change made
//! in conversation adds to an entry is cited to the operator message it
//! came from ([`conversation_source`]), as the curator cites what it writes.

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::{ScopeLocation, ToolError};
use swage_storage::{MessageHistory, MessageOrigin};
use swage_tool::context::ToolContext;
use swage_tool::tool::Audience;

use crate::memory::{
    MEMORY_CURATOR_AGENT_ID, MemoryEntry, MemoryReference, delete_entry, hold_changes, read_entry,
    scope_location_for, write_entry,
};
use crate::state::AppState;
use crate::tool::Tool;

use super::exact_text_replacement::{ReplacementError, replace_exact_text};

/// The tools' names, as the standing memory text names them and the context
/// assembly asks after them.
pub(crate) use swage_context::memory::{
    DELETE_TOOL as MEMORY_DELETE_TOOL, EDIT_TOOL as MEMORY_EDIT_TOOL,
    READ_TOOL as MEMORY_READ_TOOL, SAVE_TOOL as MEMORY_SAVE_TOOL, WRITE_TOOL as MEMORY_WRITE_TOOL,
};

/// The record's kind for a change that leaves the entry holding text,
/// whichever tool made it; the record's `tool` says which.
const ENTRY_WRITTEN: &str = "memory_entry_written";
/// The record's kind for an entry removed whole. Its record keeps the
/// summary and body the entry held, since no call restores them.
const ENTRY_DELETED: &str = "memory_entry_deleted";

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

/// A failure met while looking, before any change: the caller is told the
/// call failed and that memory is as it was, as `file_edit` tells of a
/// passage it did not find.
fn unchanged(tool: &str, message: impl std::fmt::Display) -> ToolError {
    failed(tool, format!("{message}. Nothing was changed.")).after_execution()
}

fn required_str<'a>(tool: &str, params: &'a Value, key: &str) -> Result<&'a str, ToolError> {
    params[key]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| invalid(tool, format!("Missing required argument: {key}")))
}

/// A summary is one line: it is the entry's line in the index.
fn single_line_summary<'a>(tool: &str, summary: &'a str) -> Result<&'a str, ToolError> {
    if summary.contains('\n') {
        return Err(invalid(tool, "summary must be a single line"));
    }
    Ok(summary)
}

/// The summary a call gives for an entry it adds to or edits, when it gives
/// one: left out or blank, the entry keeps the summary it has.
fn replacement_summary<'a>(tool: &str, params: &'a Value) -> Result<Option<&'a str>, ToolError> {
    params["summary"]
        .as_str()
        .filter(|summary| !summary.trim().is_empty())
        .map(|summary| single_line_summary(tool, summary))
        .transpose()
}

/// The entry a call names, resolved for the calling session: its reference,
/// the store its scope lives in, and the gateway state that reaches both
/// the store and the record.
struct EntryTarget<'ctx> {
    state: &'ctx AppState,
    reference: MemoryReference,
    location: ScopeLocation,
}

impl<'ctx> EntryTarget<'ctx> {
    /// Resolve the call's `reference` against the calling session's scope.
    async fn resolve(
        tool: &str,
        params: &Value,
        ctx: &'ctx dyn ToolContext,
    ) -> Result<Self, ToolError> {
        let reference = MemoryReference::parse(required_str(tool, params, "reference")?)
            .map_err(|error| invalid(tool, error.to_string()))?;
        let state = super::require_gateway_state(
            ctx,
            tool,
            format!("{tool} runs on the gateway host, inside a session"),
        )?;
        let (_, session_scope, _) = super::knowledge::session_topic(tool, state, ctx).await?;
        let location = scope_location_for(&reference, &session_scope)
            .map_err(|error| invalid(tool, error.to_string()))?;
        Ok(Self {
            state,
            reference,
            location,
        })
    }

    async fn read(&self) -> Result<Option<MemoryEntry>, crate::memory::MemoryError> {
        read_entry(&self.state.config_root, &self.location, &self.reference).await
    }

    /// The entry as it stands before a change to it. A store that cannot be
    /// read fails the call with its answer known: nothing was changed.
    async fn read_before_change(&self, tool: &str) -> Result<Option<MemoryEntry>, ToolError> {
        self.read().await.map_err(|error| unchanged(tool, error))
    }

    async fn write(&self, tool: &str, summary: &str, body: &str) -> Result<(), ToolError> {
        write_entry(
            &self.state.config_root,
            &self.location,
            &self.reference,
            summary,
            body,
        )
        .await
        .map_err(|error| failed(tool, error))
    }
}

/// Put one change to an entry into the unified record: which entry, from
/// which session, by which agent, through which tool. `event_kind` says
/// what became of the entry, `outcome` is the same in a word for the
/// record's summary line (`written`, `added to`), and `detail` is what the
/// change left, merged into the record's metadata.
///
/// A change that cannot be recorded is a loud failure, never a silent one:
/// the entry stands as changed and the error says so, marked as coming
/// after the work so that the caller does not make the change again.
async fn record_entry_change(
    tool: &str,
    target: &EntryTarget<'_>,
    ctx: &dyn ToolContext,
    event_kind: &str,
    outcome: &str,
    detail: Value,
) -> Result<(), ToolError> {
    let reference = target.reference.to_string();
    let mut metadata = json!({
        "reference": reference,
        "scope": target.reference.scope.label(),
        "agent_id": ctx.agent_id(),
        "tool": tool,
    });
    if let (Some(metadata), Value::Object(detail)) = (metadata.as_object_mut(), detail) {
        metadata.extend(detail);
    }
    target
        .state
        .storage
        .create_audit_event(swage_storage::NewAuditEvent {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: ctx.session_id().parse::<uuid::Uuid>().ok(),
            entity_kind: "memory_entry".into(),
            entity_id: reference.clone(),
            event_kind: event_kind.into(),
            summary: format!("memory entry {reference} {outcome}"),
            metadata,
        })
        .await
        .map_err(|error| {
            failed(
                tool,
                format!("the entry was {outcome} but its record could not be: {error}"),
            )
            .after_execution()
        })?;
    Ok(())
}

/// The source a change made in conversation is cited to: the operator
/// message the calling turn answers, in the form the curator's briefs give
/// and the Memory view links — `(conversation <id>, message <position>)`,
/// with the branch's thread between them where the turn runs on a branch.
/// A turn answers one message when exactly one operator message was
/// admitted with it. Where several were — messages queued while another
/// turn ran and drained into this one — the call cannot say which of them
/// it draws on, and a call outside a turn or a turn admitted with none has
/// no message to name: each of those cites the conversation alone, never
/// a message the fact may not have come from.
///
/// The tool writes the source because the model cannot: it is never shown
/// its conversation's id or a message's position, and the body is the only
/// place a source is kept.
async fn conversation_source(
    tool: &str,
    state: &AppState,
    ctx: &dyn ToolContext,
) -> Result<String, ToolError> {
    let conversation = ctx.session_id();
    let unread = |error: swage_core::StorageError| {
        unchanged(
            tool,
            format!("the message this change comes from could not be read: {error}"),
        )
    };
    let turn = match ctx.turn_id() {
        Some(turn_id) => state.storage.get_turn(turn_id).await.map_err(unread)?,
        None => None,
    };
    let Some(turn) = turn else {
        return Ok(format!("(conversation {conversation})"));
    };
    let admitted = state
        .storage
        .list_messages_by_thread(turn.thread_id)
        .await
        .map_err(unread)?
        .into_iter()
        .filter(|message| {
            matches!(message.origin, MessageOrigin::User)
                && message.history != MessageHistory::TranscriptOnly
                && message.turn_id == Some(turn.id)
        })
        .map(|message| message.position)
        .collect::<Vec<_>>();
    let [position] = admitted[..] else {
        return Ok(format!("(conversation {conversation})"));
    };
    let on_branch = match conversation.parse::<uuid::Uuid>() {
        Ok(session_id) => swage_storage::store::ThreadStore::list_branches_by_session(
            state.storage.as_ref(),
            session_id,
        )
        .await
        .map_err(unread)?
        .iter()
        .any(|branch| branch.child_thread_id == turn.thread_id),
        Err(_) => false,
    };
    Ok(if on_branch {
        format!(
            "(conversation {conversation}, branch {}, message {position})",
            turn.thread_id
        )
    } else {
        format!("(conversation {conversation}, message {position})")
    })
}

// ---------------------------------------------------------------------------
// memory_read
// ---------------------------------------------------------------------------

pub struct MemoryReadTool;

#[async_trait]
impl Tool for MemoryReadTool {
    fn fixed_effect(&self) -> swage_tool::session_policy::CallEffect {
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
        let target = EntryTarget::resolve(tool, &params, ctx).await?;
        match target.read().await {
            Ok(Some(entry)) => Ok(json!({
                "reference": target.reference.to_string(),
                "summary": entry.summary,
                "body": entry.body,
                "revision": revision::Revision::of(&entry).as_str(),
            })),
            Ok(None) => Err(failed(
                tool,
                format!("no memory entry is recorded at '{}'", target.reference),
            )),
            Err(error) => Err(failed(tool, error)),
        }
    }
}

// ---------------------------------------------------------------------------
// memory_write
// ---------------------------------------------------------------------------

pub(crate) mod revision;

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
        let summary = single_line_summary(tool, required_str(tool, &params, "summary")?)?;
        let body = required_str(tool, &params, "body")?;
        let target = EntryTarget::resolve(tool, &params, ctx).await?;
        let built_from = revision::Revision::given(&params);
        let _changes = hold_changes().await;
        // The write replaces everything the entry holds, so it goes through
        // only where the entry still stands in the state its body was built
        // from, compared inside the change lock so nothing lands between.
        let stands = target
            .read_before_change(tool)
            .await?
            .as_ref()
            .map(revision::Revision::of);
        if let Some(unseen) = revision::Unseen::between(built_from.as_ref(), stands.as_ref()) {
            return Err(unchanged(tool, unseen.refusal(&target.reference)));
        }
        target.write(tool, summary, body).await?;
        // What the write left, read back from the store, which trims what it
        // records: the revision a further write to this entry gives.
        let left = target
            .read()
            .await
            .ok()
            .flatten()
            .map(|entry| revision::Revision::of(&entry));
        record_entry_change(
            tool,
            &target,
            ctx,
            ENTRY_WRITTEN,
            "written",
            json!({ "summary": summary, "bytes": body.len() }),
        )
        .await?;
        let Some(left) = left else {
            return Err(failed(
                tool,
                format!(
                    "the entry at '{}' was written but could not be read back for its revision: \
                     read it with memory_read before writing it again",
                    target.reference
                ),
            )
            .after_execution());
        };
        Ok(json!({
            "reference": target.reference.to_string(),
            "recorded": true,
            "bytes": body.len(),
            "revision": left.as_str(),
        }))
    }
}

// ---------------------------------------------------------------------------
// memory_save
// ---------------------------------------------------------------------------

/// Adds to an entry, or opens one. The worked example for a tool that
/// changes one entry from a conversation: resolve the entry, make every
/// check against what it holds before the change, cite what the change
/// adds, write, record, and return what the caller tells the operator.
pub struct MemorySaveTool;

#[async_trait]
impl Tool for MemorySaveTool {
    fn name(&self) -> &str {
        MEMORY_SAVE_TOOL
    }

    fn description(&self) -> &str {
        "Add to your operator's memory something they stated or asked to have kept. `text` \
         goes at the end of the entry at `reference`, and everything the entry already \
         holds stays as it is; a reference with no entry opens one, which needs `summary`. \
         `general/<entry>` is memory about the operator, and `topic/<entry>` is memory about \
         this session's topic, which a session with no topic cannot write. The entry \
         records, after the text, which message of this conversation it was saved from, so \
         `text` gives no source. `memory_edit` changes or takes out what an entry already \
         says, and `memory_delete` removes an entry. The memory index every session reads \
         shows the entry's reference and summary, and the change is recorded. Returns the \
         reference, whether the call opened the entry, and the entry's size in bytes."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "reference": {
                    "type": "string",
                    "description": "The entry to add to. For an entry in the memory index, its reference copied as the index gives it. For a new entry, `general/<entry>` or `topic/<entry>`, where `<entry>` names the subject in one or more segments joined by `/`, each of letters, digits, hyphens and underscores."
                },
                "text": {
                    "type": "string",
                    "description": "What to add, as it should read in the entry: what your operator stated, close to their own words, and complete enough to be true when read later without this conversation."
                },
                "summary": {
                    "type": "string",
                    "description": "One sentence, on a single line, saying what the whole entry covers. It is all the index shows of the entry, so it has to be enough to pick the entry out by. Required when the call opens an entry. For an entry that exists, leave it out to keep the summary it has, and give one only where the addition changes what the entry covers."
                }
            },
            "required": ["reference", "text"]
        })
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    fn serves(&self, audience: Audience) -> bool {
        audience == Audience::Person
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let tool = self.name();
        let text = required_str(tool, &params, "text")?.trim();
        let given_summary = replacement_summary(tool, &params)?;
        let target = EntryTarget::resolve(tool, &params, ctx).await?;
        // Held from the read to the write: what the save keeps is what the
        // entry holds when the save is written.
        let _changes = hold_changes().await;
        let existing = target.read_before_change(tool).await?;
        let opened = existing.is_none();
        let kept_summary = existing.as_ref().and_then(|entry| entry.summary.as_deref());
        let Some(summary) = given_summary.or(kept_summary) else {
            return Err(invalid(
                tool,
                if opened {
                    format!(
                        "no memory entry is recorded at '{}': opening one needs `summary`, \
                         one sentence saying what the entry covers",
                        target.reference
                    )
                } else {
                    format!(
                        "the entry at '{}' has no summary yet: give `summary`, one sentence \
                         saying what the entry covers",
                        target.reference
                    )
                },
            ));
        };
        let source = conversation_source(tool, target.state, ctx).await?;
        let held = existing
            .as_ref()
            .map(|entry| entry.body.trim_end())
            .unwrap_or_default();
        let body = if held.is_empty() {
            format!("{text} {source}")
        } else {
            format!("{held}\n\n{text} {source}")
        };
        target.write(tool, summary, &body).await?;
        record_entry_change(
            tool,
            &target,
            ctx,
            ENTRY_WRITTEN,
            if opened { "opened" } else { "added to" },
            json!({ "summary": summary, "bytes": body.len(), "source": source }),
        )
        .await?;
        Ok(json!({
            "reference": target.reference.to_string(),
            "recorded": true,
            "opened": opened,
            "bytes": body.len(),
        }))
    }
}

// ---------------------------------------------------------------------------
// memory_edit
// ---------------------------------------------------------------------------

pub struct MemoryEditTool;

#[async_trait]
impl Tool for MemoryEditTool {
    fn name(&self) -> &str {
        MEMORY_EDIT_TOOL
    }

    fn description(&self) -> &str {
        "Change part of one entry of your operator's memory and leave the rest of it as it \
         is: correct what the entry says, or take one thing out of it. `old_text` quotes a \
         passage of the entry's body as `memory_read` returns it, and `new_text` takes its \
         place. A passage that is not in the body, or is there more than once, fails the \
         call with nothing changed, and the failure says which. Where `new_text` is not \
         empty, the entry records after it which message of this conversation the change \
         came from, so `new_text` gives no source. `memory_save` adds something new to an \
         entry or opens one, and `memory_delete` removes an entry whole. The change is \
         recorded. Returns the reference and the entry's size in bytes."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "reference": {
                    "type": "string",
                    "description": "The entry's reference, copied as the memory index gives it."
                },
                "old_text": {
                    "type": "string",
                    "description": "The passage to replace, as the entry's body holds it now, character for character, with enough of its surroundings to occur exactly once. When replacing or removing a statement, include the source in brackets that follows it, so that the old source goes with the old statement."
                },
                "new_text": {
                    "type": "string",
                    "description": "What takes the passage's place, as it should read in the entry. Empty takes the passage out."
                },
                "summary": {
                    "type": "string",
                    "description": "A new one-sentence summary for the entry, on a single line, for a change that alters what the entry covers. Left out, the summary stays as it is."
                }
            },
            "required": ["reference", "old_text", "new_text"]
        })
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    fn serves(&self, audience: Audience) -> bool {
        audience == Audience::Person
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let tool = self.name();
        let old_text = required_str(tool, &params, "old_text")?;
        let new_text = params["new_text"]
            .as_str()
            .ok_or_else(|| invalid(tool, "Missing required argument: new_text"))?
            .trim();
        let given_summary = replacement_summary(tool, &params)?;
        let target = EntryTarget::resolve(tool, &params, ctx).await?;
        let _changes = hold_changes().await;
        let Some(entry) = target.read_before_change(tool).await? else {
            return Err(unchanged(
                tool,
                format!("no memory entry is recorded at '{}'", target.reference),
            ));
        };
        let Some(summary) = given_summary.or(entry.summary.as_deref()) else {
            return Err(invalid(
                tool,
                format!(
                    "the entry at '{}' has no summary yet: give `summary`, one sentence \
                     saying what the entry covers",
                    target.reference
                ),
            ));
        };
        let source = if new_text.is_empty() {
            None
        } else {
            Some(conversation_source(tool, target.state, ctx).await?)
        };
        let replacement = match &source {
            Some(source) => format!("{new_text} {source}"),
            None => String::new(),
        };
        let body = replace_exact_text(&entry.body, old_text, &replacement).map_err(|error| {
            unchanged(
                tool,
                match error {
                    ReplacementError::Missing => format!(
                        "old_text is not in the body of '{}': read the entry with \
                         memory_read and quote the passage as it stands",
                        target.reference
                    ),
                    ReplacementError::Ambiguous(count) => format!(
                        "old_text is in the body of '{}' {count} times: quote more of \
                         its surroundings so that it occurs once",
                        target.reference
                    ),
                },
            )
        })?;
        target.write(tool, summary, &body).await?;
        record_entry_change(
            tool,
            &target,
            ctx,
            ENTRY_WRITTEN,
            "edited",
            json!({ "summary": summary, "bytes": body.len(), "source": source }),
        )
        .await?;
        Ok(json!({
            "reference": target.reference.to_string(),
            "recorded": true,
            "bytes": body.len(),
        }))
    }
}

// ---------------------------------------------------------------------------
// memory_delete
// ---------------------------------------------------------------------------

pub struct MemoryDeleteTool;

#[async_trait]
impl Tool for MemoryDeleteTool {
    fn name(&self) -> &str {
        MEMORY_DELETE_TOOL
    }

    fn description(&self) -> &str {
        "Remove one entry of your operator's memory, whole: its summary, its body and its \
         line in the memory index. Use it when your operator wants the entry gone, or when \
         nothing it holds is true any longer; `memory_edit` takes one thing out of an entry \
         and keeps the rest. The entry is named by its reference, copied from the memory \
         index, and a reference with no entry behind it fails saying so. No call restores a \
         deleted entry. The deletion is recorded, and the result returns the summary and \
         body the entry held, so that you can tell your operator what was removed."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "reference": {
                    "type": "string",
                    "description": "The entry's reference, copied as the memory index gives it."
                }
            },
            "required": ["reference"]
        })
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    fn serves(&self, audience: Audience) -> bool {
        audience == Audience::Person
    }

    /// Resolve the entry, remove it, and record the removal under its own
    /// kind with what the entry held, so that the record can restore what
    /// no call can. Returns the reference with the summary and body.
    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let tool = self.name();
        let target = EntryTarget::resolve(tool, &params, ctx).await?;
        let _changes = hold_changes().await;
        let removed = delete_entry(
            &target.state.config_root,
            &target.location,
            &target.reference,
        )
        .await
        .map_err(|error| failed(tool, error))?;
        let Some(entry) = removed else {
            return Err(unchanged(
                tool,
                format!("no memory entry is recorded at '{}'", target.reference),
            ));
        };
        record_entry_change(
            tool,
            &target,
            ctx,
            ENTRY_DELETED,
            "deleted",
            json!({ "summary": entry.summary, "body": entry.body }),
        )
        .await?;
        Ok(json!({
            "reference": target.reference.to_string(),
            "deleted": true,
            "summary": entry.summary,
            "body": entry.body,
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
        session_fixture(dir, named_topic).await.ctx(None)
    }

    /// A session's store, row and gateway state, from which a call's context
    /// is made with or without the turn it runs in.
    struct SessionFixture {
        storage: Arc<SqliteStorage>,
        session: swage_storage::Session,
        state: AppState,
        scratch: std::path::PathBuf,
    }

    impl SessionFixture {
        fn ctx(&self, turn_id: Option<uuid::Uuid>) -> GatewayToolContext {
            self.ctx_in(self.session.id, turn_id)
        }

        fn ctx_in(
            &self,
            session_id: uuid::Uuid,
            turn_id: Option<uuid::Uuid>,
        ) -> GatewayToolContext {
            let base = MockToolContext {
                agent_id: "test-agent".into(),
                session_id: session_id.to_string(),
                working_directory: self.scratch.clone(),
                allowed_paths: vec![],
                user_info: None,
                call_id: None,
                turn_id,
            };
            let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
            GatewayToolContext::new(&base, ws_tx, Arc::clone(&self.storage) as Arc<dyn Storage>)
                .with_app_state(Some(self.state.clone()))
        }

        /// Another session in the same scope and store, as a second
        /// conversation or the curator's session would be.
        async fn another_session(&self) -> uuid::Uuid {
            self.storage
                .create_session(NewSession {
                    topic_id: self.session.topic_id,
                    agent_id: "test-agent".into(),
                    origin: SessionOrigin::Direct,
                    metadata: None,
                    active_workspace_attachment_id: None,
                })
                .await
                .unwrap()
                .id
        }

        /// A turn in `state` on `thread_id`: the operator messages of
        /// `earlier` turns first, each with a reply, then the turn with the
        /// operator messages `admitted` with it, as a direct message or a
        /// drained queue records them.
        async fn turn_answering(
            &self,
            thread_id: uuid::Uuid,
            earlier: &[&str],
            admitted: &[&str],
            state: swage_storage::TurnState,
        ) -> uuid::Uuid {
            use swage_storage::store::{MessageStore, TurnStore};
            let append = |text: &str, role, origin, turn_id| {
                self.storage
                    .append_message(swage_storage::model::AppendMessage {
                        client_id: None,
                        thread_id,
                        turn_id,
                        role,
                        origin,
                        delivered: false,
                        content: text.into(),
                        attachments: vec![],
                        agent_id: "test-agent".into(),
                    })
            };
            for text in earlier {
                append(text, swage_core::Role::User, MessageOrigin::User, None)
                    .await
                    .unwrap();
                append(
                    text,
                    swage_core::Role::Assistant,
                    MessageOrigin::Assistant,
                    None,
                )
                .await
                .unwrap();
            }
            let turn = self
                .storage
                .create_turn(swage_storage::NewTurn {
                    thread_id,
                    agent_id: "test-agent".into(),
                    state,
                    user_input: None,
                    parent_turn_id: None,
                })
                .await
                .unwrap()
                .id;
            for text in admitted {
                append(
                    text,
                    swage_core::Role::User,
                    MessageOrigin::User,
                    Some(turn),
                )
                .await
                .unwrap();
            }
            turn
        }
    }

    async fn session_fixture(dir: &TempDir, named_topic: bool) -> SessionFixture {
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
        SessionFixture {
            storage,
            session,
            state,
            scratch,
        }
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

    #[test]
    fn the_tools_that_change_one_entry_are_a_person_s_conversation_s_alone() {
        let changing: [&dyn Tool; 3] = [&MemorySaveTool, &MemoryEditTool, &MemoryDeleteTool];
        for tool in changing {
            assert!(tool.serves(Audience::Person), "{}", tool.name());
            assert!(!tool.serves(Audience::Schedule), "{}", tool.name());
            assert!(!tool.serves(Audience::Other), "{}", tool.name());
            assert_eq!(tool.platform_holder(), None, "{}", tool.name());
        }
        assert!(MemoryReadTool.serves(Audience::Other));
        assert!(MemoryWriteTool.serves(Audience::Other));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_save_opens_an_entry_or_adds_to_one_and_keeps_what_it_held() {
        let dir = TempDir::new().unwrap();
        let ctx = ctx_for_scope(&dir, false).await;
        let source = format!("(conversation {})", ctx.session_id());

        let unsummarised = MemorySaveTool
            .execute(
                json!({ "reference": "general/people/alice", "text": "Alice lives in Leeds." }),
                &ctx,
            )
            .await
            .expect_err("a new entry needs a summary");
        assert!(
            matches!(unsummarised, ToolError::InvalidParameters { ref message, .. } if message.contains("summary"))
        );
        assert!(
            !dir.path().join("general/memory").exists(),
            "nothing was written"
        );

        let opened = MemorySaveTool
            .execute(
                json!({
                    "reference": "general/people/alice",
                    "text": "Alice lives in Leeds.",
                    "summary": "Alice is the operator's sister."
                }),
                &ctx,
            )
            .await
            .expect("open");
        assert_eq!(opened["opened"], true);

        let added = MemorySaveTool
            .execute(
                json!({ "reference": "general/people/alice", "text": "She keeps bees." }),
                &ctx,
            )
            .await
            .expect("add");
        assert_eq!(added["opened"], false);

        let read = MemoryReadTool
            .execute(json!({ "reference": "general/people/alice" }), &ctx)
            .await
            .expect("read");
        assert_eq!(
            read["summary"], "Alice is the operator's sister.",
            "a save that gives no summary keeps the entry's"
        );
        assert_eq!(
            read["body"],
            format!("Alice lives in Leeds. {source}\n\nShe keeps bees. {source}"),
            "each addition follows what the entry held and carries its source"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_edit_replaces_the_one_passage_it_quotes_and_nothing_else() {
        let dir = TempDir::new().unwrap();
        let ctx = ctx_for_scope(&dir, false).await;
        let source = format!("(conversation {})", ctx.session_id());
        MemoryWriteTool
            .execute(
                json!({
                    "reference": "general/people/alice",
                    "summary": "Alice is the operator's sister.",
                    "body": "Alice lives in Leeds (settings instruction, 2026-10-04).\n\nAlice keeps bees. Alice rides."
                }),
                &ctx,
            )
            .await
            .expect("write");
        let body_now = async || {
            MemoryReadTool
                .execute(json!({ "reference": "general/people/alice" }), &ctx)
                .await
                .expect("read")["body"]
                .clone()
        };
        let before = body_now().await;

        for (old_text, expected) in [("Alice lives in York", "not in"), ("Alice", "3 times")] {
            let refused = MemoryEditTool
                .execute(
                    json!({ "reference": "general/people/alice", "old_text": old_text, "new_text": "x" }),
                    &ctx,
                )
                .await
                .expect_err(old_text);
            assert!(refused.to_string().contains(expected), "{refused}");
            assert!(
                refused.to_string().contains("Nothing was changed."),
                "{refused}"
            );
            assert_eq!(body_now().await, before, "a failed edit changes nothing");
        }
        let missing = MemoryEditTool
            .execute(
                json!({ "reference": "general/people/bob", "old_text": "a", "new_text": "b" }),
                &ctx,
            )
            .await
            .expect_err("no entry");
        assert!(missing.to_string().contains("no memory entry"), "{missing}");

        MemoryEditTool
            .execute(
                json!({
                    "reference": "general/people/alice",
                    "old_text": "Alice lives in Leeds (settings instruction, 2026-10-04).",
                    "new_text": "Alice lives in York."
                }),
                &ctx,
            )
            .await
            .expect("correct");
        MemoryEditTool
            .execute(
                json!({ "reference": "general/people/alice", "old_text": " Alice rides.", "new_text": "" }),
                &ctx,
            )
            .await
            .expect("take out");
        assert_eq!(
            body_now().await,
            format!("Alice lives in York. {source}\n\nAlice keeps bees."),
            "the new statement carries this conversation as its source; a removal adds none"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_delete_removes_the_entry_and_returns_and_records_what_it_held() {
        let dir = TempDir::new().unwrap();
        let fixture = session_fixture(&dir, true).await;
        let ctx = fixture.ctx(None);
        MemoryWriteTool
            .execute(
                json!({
                    "reference": "topic/units/length",
                    "summary": "How this topic measures length.",
                    "body": "Metric only."
                }),
                &ctx,
            )
            .await
            .expect("write");
        MemoryWriteTool
            .execute(
                json!({
                    "reference": "topic/units",
                    "summary": "Units in general.",
                    "body": "SI."
                }),
                &ctx,
            )
            .await
            .expect("write a neighbour");

        let deleted = MemoryDeleteTool
            .execute(json!({ "reference": "topic/units/length" }), &ctx)
            .await
            .expect("delete");
        assert_eq!(deleted["deleted"], true);
        assert_eq!(deleted["summary"], "How this topic measures length.");
        assert_eq!(deleted["body"], "Metric only.");

        let gone = MemoryReadTool
            .execute(json!({ "reference": "topic/units/length" }), &ctx)
            .await
            .expect_err("the entry is gone");
        assert!(gone.to_string().contains("no memory entry"), "{gone}");
        MemoryReadTool
            .execute(json!({ "reference": "topic/units" }), &ctx)
            .await
            .expect("a neighbour stays");

        let memory = dir.path().join("topics/my-topic/memory");
        assert!(
            memory.join("units.md").exists(),
            "the neighbour's file stays"
        );
        assert!(
            !memory.join("units").exists(),
            "the directory the deletion emptied goes with it"
        );

        let records = swage_storage::store::AuditStore::list_audit_events_by_session(
            fixture.storage.as_ref(),
            fixture.session.id,
        )
        .await
        .unwrap();
        let record = records
            .iter()
            .find(|record| record.event_kind == "memory_entry_deleted")
            .expect("the deletion is recorded");
        assert_eq!(record.entity_id, "topic/units/length");
        assert_eq!(record.session_id, Some(fixture.session.id));
        assert_eq!(record.metadata["tool"], "memory_delete");
        assert_eq!(record.metadata["body"], "Metric only.");

        let again = MemoryDeleteTool
            .execute(json!({ "reference": "topic/units/length" }), &ctx)
            .await
            .expect_err("nothing left to delete");
        assert!(again.to_string().contains("no memory entry"), "{again}");
        assert!(
            again.to_string().contains("Nothing was changed."),
            "{again}"
        );
    }

    /// Changes to one entry made at the same moment each keep what the
    /// others did: every save's addition and every edit's replacement are
    /// in the entry at the end, and no edit's quoted passage survives.
    #[tokio::test(flavor = "multi_thread")]
    async fn changes_made_together_to_one_entry_each_keep_the_others() {
        let dir = TempDir::new().unwrap();
        let fixture = session_fixture(&dir, false).await;
        let seed = (0..8)
            .map(|n| format!("old fact {n}."))
            .collect::<Vec<_>>()
            .join("\n\n");
        MemoryWriteTool
            .execute(
                json!({ "reference": "general/profile", "summary": "Who the operator is.", "body": seed }),
                &fixture.ctx(None),
            )
            .await
            .expect("seed");

        let contexts = (0..16).map(|_| fixture.ctx(None)).collect::<Vec<_>>();
        let changes = contexts.iter().enumerate().map(|(n, ctx)| async move {
            if n % 2 == 0 {
                MemorySaveTool
                    .execute(
                        json!({ "reference": "general/profile", "text": format!("added fact {n}.") }),
                        ctx,
                    )
                    .await
            } else {
                let k = n / 2;
                MemoryEditTool
                    .execute(
                        json!({
                            "reference": "general/profile",
                            "old_text": format!("old fact {k}."),
                            "new_text": format!("new fact {k}.")
                        }),
                        ctx,
                    )
                    .await
            }
        });
        for result in futures::future::join_all(changes).await {
            result.expect("every change succeeds");
        }

        let body = MemoryReadTool
            .execute(
                json!({ "reference": "general/profile" }),
                &fixture.ctx(None),
            )
            .await
            .expect("read")["body"]
            .as_str()
            .unwrap()
            .to_owned();
        for n in 0..8 {
            assert!(body.contains(&format!("added fact {}.", n * 2)), "{body}");
            assert!(body.contains(&format!("new fact {n}.")), "{body}");
            assert!(!body.contains(&format!("old fact {n}.")), "{body}");
        }
    }

    /// A save that runs beside a deletion of its entry either comes after
    /// it, opening the entry afresh, or before it and goes with it: the
    /// deleted text never comes back.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_save_beside_a_deletion_never_brings_the_deleted_text_back() {
        for _ in 0..20 {
            let dir = TempDir::new().unwrap();
            let fixture = session_fixture(&dir, false).await;
            let (writer, saver, deleter) =
                (fixture.ctx(None), fixture.ctx(None), fixture.ctx(None));
            MemoryWriteTool
                .execute(
                    json!({ "reference": "general/pets", "summary": "The operator's pets.", "body": "A cat called Mog." }),
                    &writer,
                )
                .await
                .expect("seed");
            let (saved, deleted) = tokio::join!(
                MemorySaveTool.execute(
                    json!({ "reference": "general/pets", "text": "A dog called Rex.", "summary": "The operator's pets." }),
                    &saver,
                ),
                MemoryDeleteTool.execute(json!({ "reference": "general/pets" }), &deleter),
            );
            saved.expect("save");
            deleted.expect("delete");
            if let Ok(entry) = MemoryReadTool
                .execute(json!({ "reference": "general/pets" }), &writer)
                .await
            {
                let body = entry["body"].as_str().unwrap();
                assert!(!body.contains("Mog"), "the deleted text came back: {body}");
                assert!(body.contains("Rex"), "{body}");
            }
        }
    }

    fn whole_write(body: &str, revision: Option<&Value>) -> Value {
        let mut call =
            json!({ "reference": "general/pets", "summary": "The operator's pets.", "body": body });
        if let Some(revision) = revision {
            call["revision"] = revision.clone();
        }
        call
    }

    async fn read_pets(ctx: &GatewayToolContext) -> Option<Value> {
        MemoryReadTool
            .execute(json!({ "reference": "general/pets" }), ctx)
            .await
            .ok()
    }

    fn body_of(entry: &Value) -> &str {
        entry["body"].as_str().unwrap()
    }

    /// A conversation's save that lands after the curator's read is kept:
    /// a write built from that read carries its revision and is refused,
    /// and so is the same write sent with a fresh read beside it, which
    /// it was composed without. A write built from the fresh read goes
    /// through, and the revision it returns lets a further write through.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_whole_write_built_from_an_older_state_is_refused() {
        let dir = TempDir::new().unwrap();
        let fixture = session_fixture(&dir, false).await;
        let curator = fixture.ctx(None);
        let conversation = fixture.ctx_in(fixture.another_session().await, None);
        let opened = MemoryWriteTool
            .execute(whole_write("A cat called Mog.", None), &curator)
            .await
            .expect("the curator opens the entry");
        let read = read_pets(&curator).await.unwrap();
        assert_eq!(
            read["revision"], opened["revision"],
            "a write returns what a read would"
        );

        MemorySaveTool
            .execute(
                json!({ "reference": "general/pets", "text": "A dog called Rex." }),
                &conversation,
            )
            .await
            .expect("the conversation adds to it");
        let stale = whole_write("A cat called Mog, who is twelve.", Some(&read["revision"]));
        let refused = MemoryWriteTool
            .execute(stale.clone(), &curator)
            .await
            .expect_err("built before the save")
            .to_string();
        assert!(refused.contains("revision"), "{refused}");
        assert!(refused.ends_with("Nothing was changed."), "{refused}");

        // A read and the stale write in one response: the read runs first,
        // and the write still carries the revision it was built from.
        let (fresh, beside) = tokio::join!(read_pets(&curator), async {
            MemoryWriteTool.execute(stale.clone(), &curator).await
        });
        beside.expect_err("a read beside the write does not vouch for it");
        let again = MemoryWriteTool.execute(stale, &curator).await;
        again.expect_err("nor does a read that ran before it in the same response");
        assert!(body_of(&read_pets(&conversation).await.unwrap()).contains("Rex"));

        let fresh = fresh.unwrap();
        let rewritten = MemoryWriteTool
            .execute(
                whole_write(
                    &body_of(&fresh).replace("Mog.", "Mog, who is twelve."),
                    Some(&fresh["revision"]),
                ),
                &curator,
            )
            .await
            .expect("built from the fresh read");
        let kept = read_pets(&conversation).await.unwrap();
        assert!(body_of(&kept).contains("twelve") && body_of(&kept).contains("Rex"));

        MemoryWriteTool
            .execute(
                whole_write(
                    &format!("{}\n\nThree hens.", body_of(&kept)),
                    Some(&rewritten["revision"]),
                ),
                &curator,
            )
            .await
            .expect("the revision a write returns lets the next write through");
    }

    /// A write with no revision over an entry, and a write with a revision
    /// over a reference whose entry was deleted, are refused whatever the
    /// gateway remembers: a fresh gateway state, as after a restart, refuses
    /// the stale write that would bring the deleted text back.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_whole_write_is_refused_over_an_entry_or_a_deletion_it_was_not_built_from() {
        let dir = TempDir::new().unwrap();
        let fixture = session_fixture(&dir, false).await;
        let conversation = fixture.ctx(None);
        let curator = fixture.ctx_in(fixture.another_session().await, None);

        MemorySaveTool
            .execute(
                json!({ "reference": "general/pets", "text": "A dog called Rex.", "summary": "The operator's pets." }),
                &conversation,
            )
            .await
            .expect("the conversation opens it");
        let refused = MemoryWriteTool
            .execute(whole_write("A cat called Mog.", None), &curator)
            .await
            .expect_err("an entry stands and no revision was given")
            .to_string();
        assert!(refused.contains("no revision was given"), "{refused}");

        let read = read_pets(&curator).await.unwrap();
        MemoryDeleteTool
            .execute(json!({ "reference": "general/pets" }), &conversation)
            .await
            .expect("the conversation deletes it");
        let restarted = session_fixture(&dir, false).await;
        let stale = whole_write(
            &format!("{} A cat called Mog.", body_of(&read)),
            Some(&read["revision"]),
        );
        MemoryWriteTool
            .execute(stale.clone(), &restarted.ctx(None))
            .await
            .expect_err("deleted since the read, on a fresh gateway state");
        MemoryWriteTool
            .execute(stale, &curator)
            .await
            .expect_err("deleted since the read");
        assert!(
            read_pets(&conversation).await.is_none(),
            "the deletion stands"
        );

        MemoryWriteTool
            .execute(whole_write("A cat called Mog.", None), &curator)
            .await
            .expect("with nothing standing, a write without a revision opens an entry");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_in_a_turn_cites_the_operator_message_it_answers() {
        use swage_storage::store::ThreadStore;
        let dir = TempDir::new().unwrap();
        let fixture = session_fixture(&dir, false).await;
        let thread = ThreadStore::create(
            fixture.storage.as_ref(),
            swage_storage::NewThread {
                session_id: fixture.session.id,
                agent_id: "test-agent".into(),
            },
        )
        .await
        .unwrap();
        let turn = fixture
            .turn_answering(
                thread.id,
                &["Hello."],
                &["Please remember I am vegetarian."],
                swage_storage::TurnState::Processing,
            )
            .await;
        let stated = swage_storage::store::MessageStore::list_messages_by_thread(
            fixture.storage.as_ref(),
            thread.id,
        )
        .await
        .unwrap()
        .into_iter()
        .rfind(|message| matches!(message.origin, MessageOrigin::User))
        .unwrap()
        .position;

        let ctx = fixture.ctx(Some(turn));
        MemorySaveTool
            .execute(
                json!({
                    "reference": "general/profile",
                    "text": "The operator is vegetarian.",
                    "summary": "Who the operator is."
                }),
                &ctx,
            )
            .await
            .expect("save");
        let read = MemoryReadTool
            .execute(json!({ "reference": "general/profile" }), &ctx)
            .await
            .expect("read");
        assert_eq!(
            read["body"],
            format!(
                "The operator is vegetarian. (conversation {}, message {stated})",
                fixture.session.id
            )
        );
    }

    /// Messages queued while another turn ran are drained into one turn
    /// each as its own message; a change made in that turn cannot say which
    /// of them it came from, so it cites the conversation, never one of
    /// them that may not be its source.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_in_a_turn_that_drained_several_messages_cites_the_conversation() {
        use swage_storage::store::ThreadStore;
        let dir = TempDir::new().unwrap();
        let fixture = session_fixture(&dir, false).await;
        let thread = ThreadStore::create(
            fixture.storage.as_ref(),
            swage_storage::NewThread {
                session_id: fixture.session.id,
                agent_id: "test-agent".into(),
            },
        )
        .await
        .unwrap();
        let turn = fixture
            .turn_answering(
                thread.id,
                &[],
                &["Remember I am vegetarian.", "Also, what time is it?"],
                swage_storage::TurnState::Processing,
            )
            .await;

        let ctx = fixture.ctx(Some(turn));
        MemorySaveTool
            .execute(
                json!({
                    "reference": "general/profile",
                    "text": "The operator is vegetarian.",
                    "summary": "Who the operator is."
                }),
                &ctx,
            )
            .await
            .expect("save");
        let read = MemoryReadTool
            .execute(json!({ "reference": "general/profile" }), &ctx)
            .await
            .expect("read");
        assert_eq!(
            read["body"],
            format!(
                "The operator is vegetarian. (conversation {})",
                fixture.session.id
            )
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_on_a_branch_cites_the_branch_with_its_message() {
        use swage_storage::store::{MessageStore, ThreadStore};
        let dir = TempDir::new().unwrap();
        let fixture = session_fixture(&dir, false).await;
        let main = ThreadStore::create(
            fixture.storage.as_ref(),
            swage_storage::NewThread {
                session_id: fixture.session.id,
                agent_id: "test-agent".into(),
            },
        )
        .await
        .unwrap();
        fixture
            .turn_answering(
                main.id,
                &[],
                &["I live in Leeds."],
                swage_storage::TurnState::Completed,
            )
            .await;
        let cut = fixture
            .storage
            .list_messages_by_thread(main.id)
            .await
            .unwrap()
            .last()
            .unwrap()
            .id;
        let branch = fixture
            .storage
            .create_branch(main.id, cut, false)
            .await
            .unwrap();
        let turn = fixture
            .turn_answering(
                branch.child_thread_id,
                &[],
                &["Actually I moved to York."],
                swage_storage::TurnState::Processing,
            )
            .await;
        let stated = fixture
            .storage
            .list_messages_by_thread(branch.child_thread_id)
            .await
            .unwrap()
            .into_iter()
            .rfind(|message| matches!(message.origin, MessageOrigin::User))
            .unwrap()
            .position;

        let ctx = fixture.ctx(Some(turn));
        MemorySaveTool
            .execute(
                json!({
                    "reference": "general/home",
                    "text": "The operator lives in York.",
                    "summary": "Where the operator lives."
                }),
                &ctx,
            )
            .await
            .expect("save");
        let read = MemoryReadTool
            .execute(json!({ "reference": "general/home" }), &ctx)
            .await
            .expect("read");
        assert_eq!(
            read["body"],
            format!(
                "The operator lives in York. (conversation {}, branch {}, message {stated})",
                fixture.session.id, branch.child_thread_id
            )
        );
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
        assert!(
            MemorySaveTool
                .execute(
                    json!({ "reference": "general/profile", "text": "t", "summary": "s" }),
                    &base
                )
                .await
                .is_err()
        );
        assert!(
            MemoryEditTool
                .execute(
                    json!({ "reference": "general/profile", "old_text": "a", "new_text": "b" }),
                    &base
                )
                .await
                .is_err()
        );
    }
}
