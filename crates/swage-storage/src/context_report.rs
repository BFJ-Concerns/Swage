use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use swage_core::secret_masking::{mask_json_strings, mask_record_text};
use swage_protocol::client::{
    context::{AssemblyReport, CompactionRecord, ElementReport, ProviderAttemptRecord},
    provider_account::{ProviderReasoningCapture, ProviderRequestCapture, ProviderResponseCapture},
    settings::RequireApprovalEntry,
    turn_graph::{StepFiller, SuccessionAccount},
};

use crate::report_update::ReportList;

/// Mask a turn's context report before writing or sending it. Field names,
/// enum discriminants and measured metadata belong to the report itself.
/// Opaque documents and free text can contain supplied values.
pub fn mask_context_report(report: &mut AssemblyReport, secrets: &[String]) {
    mask_context_report_changed(report, secrets);
}

/// [`mask_context_report`], returning whether any field changed.
pub(crate) fn mask_context_report_changed(report: &mut AssemblyReport, secrets: &[String]) -> bool {
    if secrets.is_empty() {
        return false;
    }
    let changed = std::cell::Cell::new(false);
    let text = |text: &mut String| {
        if mask_record_text(text, secrets) {
            changed.set(true);
        }
    };
    let optional = |value: &mut Option<String>| value.iter_mut().for_each(&text);

    // Every field is named, so that one added later is masked here or said to
    // hold no text.
    let AssemblyReport {
        assembly_name,
        elements,
        loaded_skills,
        provider_attempts,
        tool_definitions,
        opening,
        compaction_applied,
        warnings,
        errors,
        declared_omissions,
        effective_tool_permissions,
        tool_scope,
        turn_graph,
        provider_visible,
        total_tokens: _,
        budget: _,
        budget_remaining: _,
        duration: _,
    } = report;
    text(assembly_name);
    loaded_skills.iter_mut().for_each(&text);
    if mask_elements(elements, secrets) {
        changed.set(true);
    }
    warnings.iter_mut().for_each(&text);
    for tool in tool_definitions {
        text(&mut tool.name);
    }
    if let Some(opening) = opening {
        opening.told.iter_mut().for_each(&text);
    }
    for error in errors {
        text(&mut error.assembly_name);
        text(&mut error.error_kind);
        text(&mut error.message);
        text(&mut error.fallback_used);
    }
    for omission in declared_omissions {
        text(&mut omission.element);
        text(&mut omission.reason);
    }
    if mask_succession(compaction_applied, Some(secrets)) {
        changed.set(true);
    }
    if let Some(permissions) = effective_tool_permissions {
        permissions.sent.iter_mut().flatten().for_each(&text);
        for tool in &mut permissions.without_effect {
            text(&mut tool.name);
        }
        permissions.allow.iter_mut().for_each(&text);
        permissions.deny.iter_mut().for_each(&text);
        for approval in &mut permissions.require_approval {
            text(match approval {
                RequireApprovalEntry::Simple(name) => name,
                RequireApprovalEntry::WithOptions(options) => &mut options.tool,
            });
        }
    }
    if let Some(scope) = tool_scope {
        let mut path = scope.effective_root.to_string_lossy().into_owned();
        if mask_record_text(&mut path, secrets) {
            scope.effective_root = path.into();
            changed.set(true);
        }
    }
    if let Some(graph) = turn_graph {
        let filler = |filler: &mut StepFiller| {
            if let StepFiller::Plugin { name } | StepFiller::Workflow { name } = filler {
                text(name);
            }
        };
        filler(&mut graph.context_program.filler);
        text(&mut graph.context_program.served);
        optional(&mut graph.context_program.fallback);
        if let SuccessionAccount::Configured {
            filler: step,
            summariser,
            served,
            fallback,
            ..
        } = &mut graph.succession
        {
            filler(step);
            text(summariser);
            optional(served);
            optional(fallback);
        }
        for hook in graph
            .hooks
            .attached
            .iter_mut()
            .chain(&mut graph.hooks.skipped)
        {
            text(&mut hook.plugin);
            optional(&mut hook.function);
            if let Some(source) = &mut hook.placed_by {
                text(&mut source.plugin);
            }
        }
        for step in &mut graph.steps {
            text(&mut step.id);
            filler(&mut step.filler);
            if let Some(source) = &mut step.placed_by {
                text(&mut source.plugin);
            }
        }
        graph.branches.iter_mut().for_each(&text);
    }
    for attempt in provider_attempts {
        if mask_attempt(attempt, secrets) {
            changed.set(true);
        }
    }
    if let Some(visible) = provider_visible {
        for model in &mut visible.runtime_serving_models {
            text(&mut model.model_id);
            text(&mut model.provider);
            optional(&mut model.provider_id);
        }
        if let Some(model) = &mut visible.effective_model {
            text(&mut model.catalogue_entry);
            text(&mut model.model_id);
            text(&mut model.provider_id);
            text(&mut model.source);
        }
        if let Some(effort) = &mut visible.effort {
            optional(&mut effort.note);
            if let Some(parameters) = &mut effort.parameters {
                for field in [&mut parameters.level, &mut parameters.switch]
                    .into_iter()
                    .flatten()
                {
                    text(&mut field.key);
                }
                optional(&mut parameters.off_level);
            }
        }
        if let Some(answer) = &mut visible.tools_withheld {
            text(&mut answer.why);
        }
        for request in &mut visible.requests {
            if mask_request(request, secrets) {
                changed.set(true);
            }
        }
        for response in &mut visible.responses {
            if mask_response(response, secrets) {
                changed.set(true);
            }
        }
        for reasoning in &mut visible.reasoning {
            if mask_reasoning(reasoning, secrets) {
                changed.set(true);
            }
        }
    }
    changed.get()
}

/// Mask each of `texts`, and say whether any changed.
fn mask_texts<'a>(texts: impl IntoIterator<Item = &'a mut String>, secrets: &[String]) -> bool {
    let mut changed = false;
    for text in texts {
        changed |= mask_record_text(text, secrets);
    }
    changed
}

fn mask_attempt(attempt: &mut ProviderAttemptRecord, secrets: &[String]) -> bool {
    let request = attempt
        .request
        .as_mut()
        .is_some_and(|request| mask_json_strings(request, secrets));
    let texts = [
        &mut attempt.id,
        &mut attempt.provider,
        &mut attempt.model_id,
        &mut attempt.route_id,
    ]
    .into_iter()
    .chain(&mut attempt.provider_id)
    .chain(attempt.destination.as_mut().map(|to| &mut to.url))
    .chain(&mut attempt.error);
    mask_texts(texts, secrets) || request
}

fn mask_request(request: &mut ProviderRequestCapture, secrets: &[String]) -> bool {
    let document = mask_json_strings(&mut request.request, secrets);
    mask_texts(&mut request.attempt_id, secrets) || document
}

fn mask_response(response: &mut ProviderResponseCapture, secrets: &[String]) -> bool {
    let witness = &mut response.witness;
    let texts = witness
        .request_id
        .iter_mut()
        .chain(&mut witness.model)
        .chain(&mut witness.terminal_event)
        .chain(&mut witness.stop_reason)
        .chain(
            witness
                .content_blocks
                .iter_mut()
                .map(|block| &mut block.block_type),
        );
    mask_texts(texts, secrets)
}

fn mask_reasoning(reasoning: &mut ProviderReasoningCapture, secrets: &[String]) -> bool {
    let details = reasoning
        .details
        .as_mut()
        .is_some_and(|details| mask_json_strings(details, secrets));
    mask_texts([&mut reasoning.content], secrets) || details
}

/// Mask one entry of a report's `list` as [`mask_context_report`] masks it in
/// its report, returning whether it changed.
pub(crate) fn mask_report_entry(list: ReportList, entry: &mut Value, secrets: &[String]) -> bool {
    fn typed<T: DeserializeOwned + Serialize>(
        entry: &mut Value,
        mask: impl FnOnce(&mut T) -> bool,
    ) -> Option<bool> {
        let mut record = T::deserialize(&*entry).ok()?;
        let changed = mask(&mut record);
        if changed {
            *entry = serde_json::to_value(record).ok()?;
        }
        Some(changed)
    }
    if secrets.is_empty() {
        return false;
    }
    match list {
        ReportList::Attempts => typed(entry, |it| mask_attempt(it, secrets)),
        ReportList::Requests => typed(entry, |it| mask_request(it, secrets)),
        ReportList::Responses => typed(entry, |it| mask_response(it, secrets)),
        ReportList::Reasoning => typed(entry, |it| mask_reasoning(it, secrets)),
        ReportList::Compactions => Some(mask_pass_value(entry, Some(secrets))),
    }
    // What has another shape keeps none of its names exempt.
    .unwrap_or_else(|| mask_json_strings(entry, secrets))
}

/// Mask a succession pass both when it is captured and when it is read
/// with a later set of secrets. Walk the serialised values so a new text
/// field is covered automatically. Only the typed identities and measures
/// are exempt. The provider request is opaque, including its field names.
pub fn mask_succession(records: &mut Vec<CompactionRecord>, secrets: Option<&[String]>) -> bool {
    if secrets.is_some_and(<[String]>::is_empty) {
        return false;
    }
    let mut changed = false;
    records.retain_mut(|record| {
        let masked = serde_json::to_value(&*record).and_then(|mut value| {
            if !mask_pass_value(&mut value, secrets) {
                return Ok(None);
            }
            serde_json::from_value(value).map(Some)
        });
        match masked {
            Ok(None) => true,
            Ok(Some(masked)) => {
                *record = masked;
                changed = true;
                true
            }
            Err(_) => {
                tracing::warn!("Omitted a succession record that could not be masked");
                changed = true;
                false
            }
        }
    });
    changed
}

fn mask_pass_value(value: &mut Value, secrets: Option<&[String]>) -> bool {
    let mut changed = false;
    match value {
        Value::Object(fields) => {
            for (name, item) in fields {
                match (name.as_str(), secrets) {
                    ("stage" | "reused_from_turn", _) => {}
                    // The compaction decision is still known when a
                    // backend cannot supply the values for masking.
                    ("element" | "requested_strategy" | "actual_strategy", None) => {}
                    ("request", Some(values)) => changed |= mask_json_strings(item, values),
                    ("request" | "response" | "provider_stop_reason", None) => {
                        *item = Value::Null;
                        changed = true;
                    }
                    _ => changed |= mask_pass_value(item, secrets),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                changed |= mask_pass_value(item, secrets);
            }
        }
        Value::String(text) => match secrets {
            Some(values) => changed = mask_record_text(text, values),
            None => {
                *text = swage_core::secret_masking::REDACTED_SECRET.into();
                changed = true;
            }
        },
        Value::Number(_) | Value::Bool(_) | Value::Null => {}
    }
    changed
}

fn mask_elements(elements: &mut [ElementReport], secrets: &[String]) -> bool {
    let mut changed = false;
    for element in elements {
        for field in [&mut element.name, &mut element.source] {
            changed |= mask_record_text(field, secrets);
        }
        for text in [&mut element.preview, &mut element.full_text]
            .into_iter()
            .flatten()
        {
            changed |= mask_record_text(text, secrets);
        }
        if let Some(nested) = &mut element.named_assembly {
            changed |= mask_record_text(&mut nested.assembly_name, secrets);
            changed |= mask_record_text(&mut nested.resolved_level, secrets);
            changed |= mask_elements(&mut nested.child_elements, secrets);
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A report made before a value was stored as a secret is masked where
    /// it is read, whichever of its texts holds the value.
    #[test]
    fn a_value_stored_since_is_masked_in_every_text_of_a_report() {
        const VALUE: &str = "tok-5f1e0c9a77";
        let id = "7a0f1f0e-3a3b-4a0e-9b47-0c5d0d3c1f11";
        let hook = json!({
            "point": "turn_start", "plugin": VALUE, "mode": "observe",
            "function": VALUE, "placed_by": { "plugin": VALUE, "revision": 1 },
        });
        let mut report = serde_json::to_value(AssemblyReport::new(VALUE)).unwrap();
        for (field, value) in [
            ("loaded_skills", json!([VALUE])),
            (
                "tool_definitions",
                json!([{ "name": VALUE, "token_count": 1 }]),
            ),
            (
                "opening",
                json!({
                    "first_sent_by": id, "opened_for": "first",
                    "told": ["Where you are", format!("The folder /work/{VALUE}")],
                }),
            ),
            ("warnings", json!([VALUE])),
            (
                "compaction_applied",
                json!([{
                    "element": "history", "requested_strategy": "trim",
                    "actual_strategy": "trim", "messages_removed": 1,
                    "tokens_before": 2, "tokens_after": 1,
                    "calls": [{"stage":"reader", "model":"test", "report":VALUE}],
                    "diagnosis": {
                        "signal": VALUE, "walls": [VALUE],
                        "synthesis": VALUE, "notes": VALUE,
                    },
                }]),
            ),
            (
                "turn_graph",
                json!({
                    "revision": 1,
                    "context_program": { "filler": { "kind": "builtin" }, "served": VALUE },
                    "succession": { "removed": true },
                    "hooks": { "attached": [hook], "skipped": [hook] },
                    "branches": [VALUE],
                }),
            ),
            (
                "provider_visible",
                json!({
                    "effort": {
                        "requested": "medium", "control": { "kind": "omitted" }, "note": VALUE,
                        "parameters": {
                            "level": { "key": VALUE, "placement": "body" },
                            "switch": { "key": VALUE, "placement": "body" },
                            "off_level": VALUE,
                        },
                    },
                    "tools_withheld": { "answer": false, "source": "model", "why": VALUE },
                }),
            ),
        ] {
            report[field] = value;
        }
        let mut report: AssemblyReport = serde_json::from_value(report).unwrap();

        assert!(mask_context_report_changed(&mut report, &[VALUE.into()]));

        let masked = serde_json::to_string(&report).unwrap();
        assert!(!masked.contains(VALUE), "{masked}");
        let told = report.opening.unwrap().told;
        assert_eq!(
            told,
            ["Where you are", "The folder /work/[REDACTED_SECRET]"]
        );
    }
}
