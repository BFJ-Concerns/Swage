//! What plugins and saved workflows changed in a turn, read back from its
//! audit trail: each change a step, a hook or a provider wrapper made, under
//! the name of what made it, with the part it was handed beside the part it
//! handed on.

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use swage_core::GatewayError;
use swage_protocol::client::context::{
    ProviderAttemptOutcome, ProviderAttemptRecord, TurnChange, TurnChangeMaker,
    TurnChangePart as Part,
};
use swage_protocol::client::turn_graph::{StepFiller, StepPosition, TurnStep};
use swage_protocol::plugin::provider_call::CallBytes;
use swage_storage::{AuditEvent, AuditEventFilter};
use uuid::Uuid;

use crate::plugin::provider_wrapper::{
    REPLY_REWRITTEN_EVENT, REWRITTEN_EVENT, ReplyEffect, bytes_of, call_bytes,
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
    let attempts: HashMap<&str, &ProviderAttemptRecord> = attempts
        .iter()
        .map(|attempt| (attempt.id.as_str(), attempt))
        .collect();

    let mut changes = Vec::new();
    let mut replies: Vec<StreamedReply> = Vec::new();
    for event in &events {
        let attempt = event.metadata["attempt_id"]
            .as_str()
            .and_then(|id| attempts.get(id));
        let round = attempt.map(|attempt| attempt.round);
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
            _ => {
                let reply = match replies.iter_mut().find(|reply| reply.is_of(event)) {
                    Some(reply) => reply,
                    None => {
                        let arriving = running
                            && attempt.is_none_or(|attempt| {
                                attempt.outcome == ProviderAttemptOutcome::Outstanding
                            });
                        replies.push_mut(StreamedReply::new(event, arriving))
                    }
                };
                reply.add(event);
                if reply.at.is_none() && !reply.edits.is_empty() {
                    reply.at = Some(changes.len());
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
            }
        }
    }
    let secrets = state.storage.registered_secret_values().current();
    // From the last, so each place still holds once a later one is taken out.
    // A wrapper might have held parts before making its first edit.
    replies.sort_by_key(|reply| reply.at);
    for reply in replies.into_iter().rev() {
        let Some(at) = reply.at else { continue };
        match reply.change(&secrets) {
            Some((before, after)) => {
                changes[at].before = before;
                changes[at].after = after;
            }
            None => {
                changes.remove(at);
            }
        }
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
    let (before, after) =
        if changed == Part::SummaryRequest || (changed == Part::Context && !before_site) {
            // Only the messages pass on. An after-assembly step may omit
            // the report, and a summary request names the model differently
            // from its result.
            let (before, after) = what_changed(
                &metadata["input"]["messages"],
                &metadata["result"]["messages"],
            )?;
            (json!({ "messages": before }), json!({ "messages": after }))
        } else {
            what_changed(&metadata["input"], &metadata["result"])?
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
    at: Option<usize>,
    /// The reply may still be on its way.
    arriving: bool,
    /// Parts without a comparison predate the per-part record.
    compared: bool,
    held: Vec<&'a Value>,
    edits: Vec<&'a Value>,
}

impl<'a> StreamedReply<'a> {
    fn new(event: &'a AuditEvent, arriving: bool) -> Self {
        Self {
            plugin: &event.entity_id,
            wrapper: &event.metadata["wrapper"],
            call: &event.metadata["call_id"],
            at: None,
            arriving,
            compared: false,
            held: Vec::new(),
            edits: Vec::new(),
        }
    }

    fn is_of(&self, event: &AuditEvent) -> bool {
        self.plugin == event.entity_id
            && *self.wrapper == event.metadata["wrapper"]
            && *self.call == event.metadata["call_id"]
    }

    fn add(&mut self, event: &'a AuditEvent) {
        for part in event.metadata["parts"].as_array().into_iter().flatten() {
            match serde_json::from_value(part["effect"].clone()).ok() {
                Some(ReplyEffect::Held) => self.held.push(part),
                Some(ReplyEffect::Returned) => self.held.clear(),
                Some(ReplyEffect::Changed) => {
                    self.compared = true;
                    self.edits.append(&mut self.held);
                    self.edits.push(part);
                }
                None => self.edits.push(part),
            }
        }
    }

    /// Only settled edits belong here. A Stop can leave the wrapper holding
    /// part of a reply even after it has made a genuine change.
    fn change(self, secrets: &[String]) -> Option<(Value, Value)> {
        let mut handed = Vec::new();
        let mut passed = Vec::new();
        for part in self.edits {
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
        if !self.compared && self.arriving && handed.starts_with(&passed) {
            return None;
        }
        // Each piece was masked on its own; a secret the pieces split is
        // whole only here.
        let shown = |bytes: &[u8]| match call_bytes(bytes) {
            CallBytes::Text(mut text) => {
                swage_core::secret_masking::mask_record_text(&mut text, secrets);
                text
            }
            CallBytes::Base64(encoded) => encoded,
        };
        let before = shown(&handed);
        let after = shown(&passed);
        (self.compared || before != after).then(|| (json!(before), json!(after)))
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

/// Whether two values say the same. A script hands `1.0` back as `1`, which
/// is no change of its own.
fn same(one: &Value, other: &Value) -> bool {
    match (one, other) {
        (Value::Number(one), Value::Number(other)) => {
            one == other || (one.is_f64() || other.is_f64()) && one.as_f64() == other.as_f64()
        }
        (Value::Array(one), Value::Array(other)) => {
            one.len() == other.len() && one.iter().zip(other).all(|(one, other)| same(one, other))
        }
        (Value::Object(one), Value::Object(other)) => {
            one.len() == other.len()
                && one
                    .iter()
                    .all(|(key, one)| other.get(key).is_some_and(|other| same(one, other)))
        }
        _ => one == other,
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
