//! What plugins and saved workflows changed in a turn, read back from its
//! audit trail: each change a step, a hook or a provider wrapper made, under
//! the name of what made it, with the part it was handed beside the part it
//! handed on.

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use swage_core::{GatewayError, json::same};
use swage_protocol::client::context::{
    ProviderAttemptOutcome, ProviderAttemptRecord, TurnChange, TurnChangeMaker,
    TurnChangePart as Part,
};
use swage_protocol::client::turn_graph::{StepFiller, StepPosition, TurnStep};
use swage_protocol::plugin::isolate::StepMessage;
use swage_protocol::plugin::provider_call::CallBytes;
use swage_storage::{AuditEvent, AuditEventFilter};
use uuid::Uuid;

use crate::plugin::provider_wrapper::{
    REPLY_COMPARED_EVENT, REPLY_REWRITTEN_EVENT, REWRITTEN_EVENT, bytes_of, call_bytes,
};
use crate::plugin::slot::InboundRewrite;
use crate::state::AppState;

/// The most of one string a change shows. The audit trail keeps it whole.
const MAX_SHOWN_CHARS: usize = 16_000;

/// The changes made in `turn_id`, in the order they were made. `attempts`
/// are the turn's provider attempts, which give a wrapped call its round.
/// While the turn is `running`, a wrapper may still be holding part of a
/// reply it will hand on as it came.
pub(crate) async fn turn_changes(
    state: &AppState,
    turn_id: Uuid,
    attempts: &[ProviderAttemptRecord],
    running: bool,
) -> Result<Vec<TurnChange>, GatewayError> {
    // Read the kinds together. The store breaks timestamp ties by insertion
    // order, including between a hook and the step that used its answer.
    let mut events = state
        .storage
        .list_audit_events_filtered(AuditEventFilter {
            turn_id: Some(turn_id),
            event_kinds: vec![
                InboundRewrite::EVENT_KIND,
                "turn_graph_step",
                "tool_call_rewritten",
                "tool_call_refused",
                REWRITTEN_EVENT,
                REPLY_REWRITTEN_EVENT,
                REPLY_COMPARED_EVENT,
            ],
            limit: usize::MAX,
            ..Default::default()
        })
        .await
        .map_err(GatewayError::Storage)?;
    if events.is_empty() {
        return Ok(Vec::new());
    }
    events.reverse();
    // An API request retains its reserved id when admission is cancelled
    // and the message goes back in the queue. Its next turn has a new
    // creation time. Keep the abandoned rewrites in the audit trail alone.
    if events
        .iter()
        .any(|event| event.event_kind == InboundRewrite::EVENT_KIND)
        && let Some(turn) = state
            .storage
            .get_turn(turn_id)
            .await
            .map_err(GatewayError::Storage)?
    {
        events.retain(|event| {
            event.event_kind != InboundRewrite::EVENT_KIND || event.created_at >= turn.created_at
        });
    }
    let calls = state
        .storage
        .list_tool_calls_by_turn(turn_id)
        .await
        .map_err(GatewayError::Storage)?;
    let mut tools = HashMap::new();
    let mut unique = HashMap::new();
    for (index, call) in calls.iter().enumerate() {
        tools.insert(call.id.to_string(), index);
        // Older records have only the provider's id. Never guess between
        // two calls that share it.
        unique
            .entry(call.call_id.as_str())
            .and_modify(|entry| *entry = None)
            .or_insert(Some(index));
    }
    let attempts: HashMap<&str, &ProviderAttemptRecord> = attempts
        .iter()
        .map(|attempt| (attempt.id.as_str(), attempt))
        .collect();

    // Place the entire reply at its first rewrite. The comparison is
    // written later, sometimes after a stopped turn has already ended.
    let mut replies = HashMap::<&str, StreamedReply>::new();
    for event in &events {
        let Some(call) = event.metadata["call_id"].as_str() else {
            continue;
        };
        match event.event_kind.as_str() {
            REPLY_REWRITTEN_EVENT => replies.entry(call).or_default().parts.push(event),
            REPLY_COMPARED_EVENT => {
                replies.entry(call).or_default().comparison =
                    event.metadata["changes"].as_array().map(Vec::as_slice)
            }
            _ => {}
        }
    }
    let secrets = state.storage.registered_secret_values().current();
    let mut changes = Vec::new();
    for event in &events {
        let attempt = event.metadata["attempt_id"]
            .as_str()
            .and_then(|id| attempts.get(id));
        let round = attempt.map(|attempt| attempt.round);
        let start = changes.len();
        match event.event_kind.as_str() {
            "turn_graph_step" => changes.extend(step_change(event)),
            InboundRewrite::EVENT_KIND => {
                changes.extend(hook_change(event, "message_inbound", Part::Message));
            }
            "tool_call_rewritten" => {
                changes.extend(hook_change(event, "tool_call", Part::ToolCall));
            }
            "tool_call_refused" => {
                changes.extend(hook_change(event, "tool_call", Part::ToolRefusal));
            }
            REWRITTEN_EVENT => changes.extend(request_change(event, round)),
            REPLY_REWRITTEN_EVENT => {
                let Some(reply) = event.metadata["call_id"]
                    .as_str()
                    .and_then(|call| replies.remove(call))
                else {
                    continue;
                };
                let arriving = running
                    && attempt.is_none_or(|attempt| {
                        attempt.outcome == ProviderAttemptOutcome::Outstanding
                    });
                changes.extend(reply.changes(&secrets, arriving, round));
            }
            _ => {}
        }
        for change in &mut changes[start..] {
            let Some(id) = change.call_id.as_deref() else {
                continue;
            };
            let call = match event.metadata.get("tool_call_record_id") {
                Some(record) => record.as_str().and_then(|key| tools.get(key).copied()),
                None => unique.get(id).copied().flatten(),
            };
            if let Some(index) = call {
                let call = &calls[index];
                // Each hook and before-step saw its own input. A result
                // belongs to the invocation admitted after all rewrites.
                if change.changed == Part::ToolResult {
                    change.tool = call
                        .admitted_as
                        .as_ref()
                        .map(|invocation| invocation.tool.clone());
                }
                change.tool.get_or_insert_with(|| call.tool.clone());
                // Nested calls have their own position counter. Their round
                // belongs to the outer call, as in the conversation view.
                let outer = &calls[swage_storage::model::outermost_call(&calls, index)];
                if outer.parent_call_id.is_none() {
                    change.round = usize::try_from(outer.provider_round).ok();
                }
            }
        }
    }
    for change in &mut changes {
        shorten(&mut change.before);
        shorten(&mut change.after);
    }
    Ok(changes)
}

/// What an added step changed in the value its site handed it; `None` where
/// it failed or handed the value back as it was. A step in a site's own
/// place changes nothing: the turn's graph account says what served there.
fn step_change(event: &AuditEvent) -> Option<TurnChange> {
    let metadata = &event.metadata;
    if metadata["outcome"] != "completed" {
        return None;
    }
    let step: TurnStep = serde_json::from_value(metadata["step"].clone()).ok()?;
    let before_site = match step.position {
        StepPosition::Before => true,
        StepPosition::After => false,
        StepPosition::Body => return None,
    };
    let changed = match (metadata["site"].as_str()?, before_site) {
        ("context_program", _) => Part::Context,
        ("model_call", true) => Part::Request,
        ("model_call", false) => Part::Reply,
        ("tool_dispatch", true) => Part::ToolCall,
        ("tool_dispatch", false) => Part::ToolResult,
        // The curator's brief is the message its turn starts with.
        ("curator", true) => Part::Message,
        ("curator", false) => Part::Reply,
        (_, true) => Part::SummaryRequest,
        (_, false) => Part::Summary,
    };
    let (before, after) = match (changed, before_site) {
        // Only the messages pass on. An after-assembly step may omit
        // the report, and a summary request names the model differently
        // from its result.
        (Part::SummaryRequest | Part::Request, _) | (Part::Context, false) => {
            let (before, after) = what_changed(
                &messages_as_read(&metadata["input"]["messages"]),
                &messages_as_read(&metadata["result"]["messages"]),
            )?;
            (json!({ "messages": before }), json!({ "messages": after }))
        }
        // Only the elements are the step's to change.
        (Part::Context, true) => {
            let (before, after) = what_changed(
                &elements_as_read(&metadata["input"]["elements"]),
                &elements_as_read(&metadata["result"]["elements"]),
            )?;
            (json!({ "elements": before }), json!({ "elements": after }))
        }
        _ => what_changed(&metadata["input"], &metadata["result"])?,
    };
    // Where a trial can put one plugin in another's place, the record gives
    // the location, which stands for whichever was drawn. A record that does
    // not say whether one could is read as though it could.
    let by = match step.filler {
        StepFiller::Plugin { ref name } if metadata.get("location").is_some_and(Value::is_null) => {
            TurnChangeMaker::Plugin { name: name.clone() }
        }
        StepFiller::Plugin { .. } => TurnChangeMaker::Location {
            location: format!("slot.{}", step.function_name()),
        },
        StepFiller::Workflow { ref name } => TurnChangeMaker::Workflow { name: name.clone() },
        StepFiller::Builtin => return None,
    };
    Some(TurnChange {
        by,
        changed,
        step: Some(step.id),
        round: metadata["round"].as_u64().and_then(|n| n.try_into().ok()),
        call_id: metadata["input"]["call_id"].as_str().map(str::to_owned),
        tool: match changed {
            Part::ToolCall => metadata["input"]["name"].as_str().map(str::to_owned),
            _ => None,
        },
        before,
        after,
    })
}

/// `messages` as the host reads them from a step: an optional field left out
/// and one given as empty say the same, and a field no message has is not
/// read. One that does not read as a message stays as it was recorded.
fn messages_as_read(messages: &Value) -> Value {
    let Value::Array(messages) = messages else {
        return messages.clone();
    };
    messages
        .iter()
        .map(|message| {
            serde_json::from_value::<StepMessage>(message.clone())
                .and_then(serde_json::to_value)
                .unwrap_or_else(|_| message.clone())
        })
        .collect()
}

/// The parts of a context's `elements` that are read from a step before it.
/// An element's `messages` and `report` are there for the step to read, and
/// it may leave them out.
fn elements_as_read(elements: &Value) -> Value {
    let Value::Array(elements) = elements else {
        return elements.clone();
    };
    elements
        .iter()
        .map(|element| {
            json!({
                "name": element["name"],
                "priority": element["priority"],
                "rendered_messages": messages_as_read(&element["rendered_messages"]),
            })
        })
        .collect()
}

/// What a hook at `point` changed in the `changed` part it was handed.
fn hook_change(event: &AuditEvent, point: &str, changed: Part) -> Option<TurnChange> {
    let metadata = &event.metadata;
    let (before, after) = if changed == Part::ToolRefusal {
        (
            json!({"name": metadata["name"]}),
            json!({"reason": metadata["reason"]}),
        )
    } else {
        what_changed(&metadata["from"], &metadata["to"])?
    };
    let by = match metadata["location"].as_str() {
        Some(location) if location != point => TurnChangeMaker::Location {
            location: location.to_owned(),
        },
        _ => TurnChangeMaker::Plugin {
            name: event.entity_id.clone(),
        },
    };
    Some(TurnChange {
        by,
        changed,
        step: None,
        round: None,
        call_id: metadata["call_id"].as_str().map(str::to_owned),
        tool: match changed {
            Part::ToolCall => metadata["from"]["name"].as_str(),
            Part::ToolRefusal => metadata["name"].as_str(),
            _ => None,
        }
        .map(str::to_owned),
        before,
        after,
    })
}

fn request_change(event: &AuditEvent, round: Option<usize>) -> Option<TurnChange> {
    let change = event.metadata.get("change")?.as_object()?;
    Some(TurnChange {
        by: wrapper_maker(event),
        changed: Part::Request,
        step: None,
        round,
        call_id: None,
        tool: None,
        before: change.get("before")?.clone(),
        after: change.get("after")?.clone(),
    })
}

/// A wrapper that serves a location variants can stand at is named by that
/// location, as its calls' reasons name it.
fn wrapper_maker(event: &AuditEvent) -> TurnChangeMaker {
    match event.metadata["location"].as_str() {
        Some(location) => TurnChangeMaker::Location {
            location: location.to_owned(),
        },
        None => TurnChangeMaker::Plugin {
            name: event.entity_id.clone(),
        },
    }
}

/// All wrappers of one call. The reader nearest the provider is first,
/// regardless of which part each wrapper changed.
#[derive(Default)]
struct StreamedReply<'a> {
    parts: Vec<&'a AuditEvent>,
    comparison: Option<&'a [Value]>,
}

impl StreamedReply<'_> {
    fn changes(
        mut self,
        secrets: &[String],
        arriving: bool,
        round: Option<usize>,
    ) -> Vec<TurnChange> {
        let order = |event: &AuditEvent| event.metadata["reply_order"].as_u64();
        self.parts.sort_by_key(|event| order(event));
        let mut changes = Vec::new();
        while let Some(&first) = self.parts.first() {
            let mut pieces = Vec::new();
            self.parts.retain(|event| {
                if event.entity_id == first.entity_id
                    && event.metadata["wrapper"] == first.metadata["wrapper"]
                    && order(event) == order(first)
                {
                    pieces.push(*event);
                    false
                } else {
                    true
                }
            });
            let difference = match (self.comparison, order(first)) {
                (Some(comparison), Some(index)) => {
                    comparison.get(index as usize).and_then(|change| {
                        Some((change.get("before")?.clone(), change.get("after")?.clone()))
                    })
                }
                (None, Some(_)) if arriving => None,
                _ => joined_change(&pieces, secrets, arriving),
            };
            if let Some((before, after)) = difference {
                changes.push(TurnChange {
                    by: wrapper_maker(first),
                    changed: Part::Reply,
                    step: None,
                    round,
                    call_id: None,
                    tool: None,
                    before,
                    after,
                });
            }
        }
        changes
    }
}

/// Older calls and a gateway killed before it could record the comparison
/// have only the individually masked rewrites to go by.
fn joined_change(
    pieces: &[&AuditEvent],
    secrets: &[String],
    arriving: bool,
) -> Option<(Value, Value)> {
    let mut handed = Vec::new();
    let mut passed = Vec::new();
    for event in pieces {
        for part in event.metadata["parts"].as_array().into_iter().flatten() {
            for (side, bytes) in [
                (&mut handed, &part["handed"]),
                (&mut passed, &part["passed"]),
            ] {
                if let Some(bytes) = serde_json::from_value(bytes.clone())
                    .ok()
                    .and_then(|bytes| bytes_of(&bytes))
                {
                    side.extend_from_slice(&bytes);
                }
            }
        }
    }
    if arriving && handed.starts_with(&passed) {
        return None;
    }
    let shown = |bytes: &[u8]| match call_bytes(bytes) {
        CallBytes::Text(mut text) => {
            swage_core::secret_masking::mask_record_text(&mut text, secrets);
            text
        }
        CallBytes::Base64(encoded) => encoded,
    };
    what_changed(&json!(shown(&handed)), &json!(shown(&passed)))
}

/// Mask registered secret values in what `change` shows, for a value
/// registered since the change was recorded.
pub(crate) fn mask(change: &mut TurnChange, secrets: &[String]) {
    use swage_core::secret_masking::{mask_json_strings, mask_record_text};
    match &mut change.by {
        TurnChangeMaker::Plugin { name }
        | TurnChangeMaker::Workflow { name }
        | TurnChangeMaker::Location { location: name } => {
            mask_record_text(name, secrets);
        }
    }
    for text in [&mut change.step, &mut change.call_id, &mut change.tool]
        .into_iter()
        .flatten()
    {
        mask_record_text(text, secrets);
    }
    mask_json_strings(&mut change.before, secrets);
    mask_json_strings(&mut change.after, secrets);
}

/// The parts of `before` and `after` that differ, or `None` where nothing
/// does: an object's fields that differ, and a list without the items both
/// begin and end with. A field only one side has is a difference whatever it
/// holds: leaving `false` out can mean something else than saying it.
pub(crate) fn what_changed(before: &Value, after: &Value) -> Option<(Value, Value)> {
    if same(before, after) {
        return None;
    }
    match (before, after) {
        (Value::Object(old), Value::Object(new)) => {
            let mut was = Map::new();
            let mut is = Map::new();
            for key in old
                .keys()
                .chain(new.keys().filter(|key| !old.contains_key(*key)))
            {
                match (old.get(key), new.get(key)) {
                    (Some(old), Some(new)) => {
                        if let Some((old, new)) = what_changed(old, new) {
                            was.insert(key.clone(), old);
                            is.insert(key.clone(), new);
                        }
                    }
                    (Some(old), None) => {
                        was.insert(key.clone(), old.clone());
                    }
                    (None, Some(new)) => {
                        is.insert(key.clone(), new.clone());
                    }
                    (None, None) => {}
                }
            }
            Some((was.into(), is.into()))
        }
        (Value::Array(old), Value::Array(new)) => {
            let start = old
                .iter()
                .zip(new)
                .take_while(|(old, new)| same(old, new))
                .count();
            let (old, new) = (&old[start..], &new[start..]);
            let end = old
                .iter()
                .rev()
                .zip(new.iter().rev())
                .take_while(|(old, new)| same(old, new))
                .count();
            Some((json!(old[..old.len() - end]), json!(new[..new.len() - end])))
        }
        _ => Some((before.clone(), after.clone())),
    }
}

fn shorten(value: &mut Value) {
    match value {
        Value::String(text) => {
            if let Some((cut, _)) = text.char_indices().nth(MAX_SHOWN_CHARS) {
                let left = text[cut..].chars().count();
                text.truncate(cut);
                text.push_str(&format!(
                    "… ({left} more characters, kept in the audit log)"
                ));
            }
        }
        Value::Array(items) => items.iter_mut().for_each(shorten),
        Value::Object(fields) => fields.values_mut().for_each(shorten),
        _ => {}
    }
}

#[cfg(test)]
#[path = "changes/tests.rs"]
mod tests;
