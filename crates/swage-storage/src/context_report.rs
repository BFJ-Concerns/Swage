use serde_json::Value;
use swage_core::secret_masking::{mask_json_strings, mask_record_text};
use swage_protocol::client::{
    context::{AssemblyReport, ElementReport},
    settings::RequireApprovalEntry,
    turn_graph::{StepFiller, SuccessionAccount},
};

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
    let document = |value: &mut Value| {
        if mask_json_strings(value, secrets) {
            changed.set(true);
        }
    };

    text(&mut report.assembly_name);
    report.loaded_skills.iter_mut().for_each(&text);
    if mask_elements(&mut report.elements, secrets) {
        changed.set(true);
    }
    report.warnings.iter_mut().for_each(&text);
    for error in &mut report.errors {
        text(&mut error.assembly_name);
        text(&mut error.error_kind);
        text(&mut error.message);
        text(&mut error.fallback_used);
    }
    for omission in &mut report.declared_omissions {
        text(&mut omission.element);
        text(&mut omission.reason);
    }
    for record in &mut report.compaction_applied {
        text(&mut record.element);
        text(&mut record.requested_strategy);
        text(&mut record.actual_strategy);
        optional(&mut record.failure_reason);
        optional(&mut record.focus);
        for call in &mut record.calls {
            text(&mut call.model);
            optional(&mut call.report);
            optional(&mut call.failure_reason);
            call.request.iter_mut().for_each(&document);
            optional(&mut call.response);
            optional(&mut call.provider_stop_reason);
        }
        if let Some(diagnosis) = &mut record.diagnosis {
            text(&mut diagnosis.signal);
            diagnosis.walls.iter_mut().for_each(&text);
            optional(&mut diagnosis.synthesis);
        }
    }
    if let Some(permissions) = &mut report.effective_tool_permissions {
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
    if let Some(scope) = &mut report.tool_scope {
        let mut path = scope.effective_root.to_string_lossy().into_owned();
        if mask_record_text(&mut path, secrets) {
            scope.effective_root = path.into();
            changed.set(true);
        }
    }
    if let Some(graph) = &mut report.turn_graph {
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
        }
        graph.branches.iter_mut().for_each(&text);
    }
    for attempt in &mut report.provider_attempts {
        text(&mut attempt.id);
        text(&mut attempt.provider);
        optional(&mut attempt.provider_id);
        text(&mut attempt.model_id);
        text(&mut attempt.route_id);
        if let Some(destination) = &mut attempt.destination {
            text(&mut destination.url);
        }
        attempt.request.iter_mut().for_each(&document);
        optional(&mut attempt.error);
    }
    if let Some(visible) = &mut report.provider_visible {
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
        }
        for request in &mut visible.requests {
            optional(&mut request.attempt_id);
            document(&mut request.request);
        }
        for response in &mut visible.responses {
            let witness = &mut response.witness;
            optional(&mut witness.request_id);
            optional(&mut witness.terminal_event);
            optional(&mut witness.stop_reason);
            for block in &mut witness.content_blocks {
                text(&mut block.block_type);
            }
        }
        for reasoning in &mut visible.reasoning {
            text(&mut reasoning.content);
            reasoning.details.iter_mut().for_each(&document);
        }
    }
    changed.get()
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
