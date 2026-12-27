//! What plugins and saved workflows changed in a turn, read back from its
//! audit trail: each change a step, a hook or a provider wrapper made, under
//! the name of what made it, with the part it was handed beside the part it
//! handed on.

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use swage_core::GatewayError;
use swage_protocol::client::context::{
    ProviderAttemptRecord, TurnChange, TurnChangeMaker, TurnChangePart as Part,
};
use swage_protocol::client::turn_graph::{StepFiller, StepPosition, TurnStep};
use swage_storage::{AuditEvent, AuditEventFilter};
use uuid::Uuid;

use crate::plugin::provider_wrapper::{REPLY_REWRITTEN_EVENT, REWRITTEN_EVENT};
use crate::plugin::slot::InboundRewrite;
use crate::state::AppState;

/// The most of one string a change shows. The audit trail keeps it whole.
const MAX_SHOWN_CHARS: usize = 16_000;

/// The changes made in `turn_id`, in the order they were made. `attempts`
/// are the turn's provider attempts, which give a wrapped call its round.
pub(crate) async fn turn_changes(
    state: &AppState,
    turn_id: Uuid,
    attempts: &[ProviderAttemptRecord],
) -> Result<Vec<TurnChange>, GatewayError> {
    let mut events = Vec::new();
    for kind in [
        InboundRewrite::EVENT_KIND,
        "turn_graph_step",
        "tool_call_rewritten",
        REWRITTEN_EVENT,
        REPLY_REWRITTEN_EVENT,
    ] {
        let mut page = state
            .storage
            .list_audit_events_filtered(AuditEventFilter {
                turn_id: Some(turn_id),
                event_kind: Some(kind.to_owned()),
                limit: usize::MAX,
                ..Default::default()
            })
            .await
            .map_err(GatewayError::Storage)?;
        page.reverse();
        events.extend(page);
    }
    if events.is_empty() {
        return Ok(Vec::new());
    }
    // Stable, so events of one kind stamped alike stay as they were written.
    events.sort_by_key(|event| event.created_at);
    let tools: HashMap<String, String> = state
        .storage
        .list_tool_calls_by_turn(turn_id)
        .await
        .map_err(GatewayError::Storage)?
        .into_iter()
        .map(|call| (call.call_id, call.tool))
        .collect();
    let rounds: HashMap<&str, usize> = attempts
        .iter()
        .map(|attempt| (attempt.id.as_str(), attempt.round))
        .collect();

    let mut changes = Vec::new();
    let mut replies: Vec<StreamedReply> = Vec::new();
    for event in &events {
        let round = event.metadata["attempt_id"]
            .as_str()
            .and_then(|attempt| rounds.get(attempt).copied());
        match event.event_kind.as_str() {
            "turn_graph_step" => changes.extend(step_change(event)),
            InboundRewrite::EVENT_KIND => {
                changes.extend(hook_change(event, "message_inbound", Part::Message));
            }
            "tool_call_rewritten" => {
                changes.extend(hook_change(event, "tool_call", Part::ToolCall));
            }
            REWRITTEN_EVENT => changes.extend(request_change(event, round)),
            // A streamed reply is recorded as it is passed on, piece by
            // piece: its pieces are one change.
            _ => match replies.iter_mut().find(|reply| reply.is_of(event)) {
                Some(reply) => reply.add(event),
                None => {
                    replies.push(StreamedReply::new(event, changes.len()));
                    changes.push(TurnChange {
                        by: wrapper_maker(event),
                        changed: Part::Reply,
                        step: None,
                        round,
                        call_id: None,
                        tool: None,
                        before: Value::Null,
                        after: Value::Null,
                    });
                }
            },
        }
    }
    for reply in replies {
        let change = &mut changes[reply.at];
        change.before = Value::String(reply.handed);
        change.after = Value::String(reply.passed);
    }
    for change in &mut changes {
        change.tool = change
            .call_id
            .as_ref()
            .and_then(|call_id| tools.get(call_id).cloned());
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
    let (before, after) = what_changed(&metadata["input"], &metadata["result"])?;
    // The record names what served the step. Where that is a variant drawn
    // in the named filler's place, the step's location stands for it.
    let by = match step.filler {
        StepFiller::Plugin { ref name }
            if metadata["implementation"] == format!("plugin {name}") =>
        {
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
        round: None,
        call_id: metadata["input"]["call_id"].as_str().map(str::to_owned),
        tool: None,
        before,
        after,
    })
}

/// What a hook at `point` changed in the `changed` part it was handed.
fn hook_change(event: &AuditEvent, point: &str, changed: Part) -> Option<TurnChange> {
    let metadata = &event.metadata;
    let (before, after) = what_changed(&metadata["from"], &metadata["to"])?;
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
        tool: None,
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

/// One wrapper's rewrites of one attempt's reply, gathered.
struct StreamedReply<'a> {
    plugin: &'a str,
    wrapper: &'a Value,
    call: &'a Value,
    /// Where its change stands among the turn's.
    at: usize,
    handed: String,
    passed: String,
}

impl<'a> StreamedReply<'a> {
    fn new(event: &'a AuditEvent, at: usize) -> Self {
        let mut reply = Self {
            plugin: &event.entity_id,
            wrapper: &event.metadata["wrapper"],
            call: &event.metadata["call_id"],
            at,
            handed: String::new(),
            passed: String::new(),
        };
        reply.add(event);
        reply
    }

    fn is_of(&self, event: &AuditEvent) -> bool {
        self.plugin == event.entity_id
            && *self.wrapper == event.metadata["wrapper"]
            && *self.call == event.metadata["call_id"]
    }

    fn add(&mut self, event: &AuditEvent) {
        for part in event.metadata["parts"].as_array().into_iter().flatten() {
            for (side, bytes) in [
                (&mut self.handed, &part["handed"]),
                (&mut self.passed, &part["passed"]),
            ] {
                if let Some(text) = bytes["text"].as_str().or(bytes["base64"].as_str()) {
                    side.push_str(text);
                }
            }
        }
    }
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
/// begin and end with. A field one side lacks and the other holds empty says
/// the same thing twice, and is no difference.
pub(crate) fn what_changed(before: &Value, after: &Value) -> Option<(Value, Value)> {
    if before == after {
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
                    (Some(old), None) if !says_nothing(old) => {
                        was.insert(key.clone(), old.clone());
                    }
                    (None, Some(new)) if !says_nothing(new) => {
                        is.insert(key.clone(), new.clone());
                    }
                    _ => {}
                }
            }
            (!was.is_empty() || !is.is_empty()).then_some((was.into(), is.into()))
        }
        (Value::Array(old), Value::Array(new)) => {
            let start = old
                .iter()
                .zip(new)
                .take_while(|(old, new)| old == new)
                .count();
            let (old, new) = (&old[start..], &new[start..]);
            let end = old
                .iter()
                .rev()
                .zip(new.iter().rev())
                .take_while(|(old, new)| old == new)
                .count();
            Some((json!(old[..old.len() - end]), json!(new[..new.len() - end])))
        }
        _ => Some((before.clone(), after.clone())),
    }
}

fn says_nothing(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        _ => false,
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
