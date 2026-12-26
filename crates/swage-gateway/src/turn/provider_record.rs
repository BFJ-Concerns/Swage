//! What the provider was shown and what came back, as the turn's durable
//! record: the provider-visible capture in the context snapshot (requests
//! redacted of every registered secret value, response witnesses, reasoning,
//! the effective model and resolved effort) and the per-round provider
//! records opened when a request leaves and settled when its round ends.
//!
//! One seam serves both turn paths — the ordinary coordinator and the
//! delegated child — so redaction cannot drift between them. The durability
//! contract (record_durability.rs) classifies every persistence site here:
//! the provider round record is reconstructive, its loss named through
//! `record_reconstruction_gap` and escalated only when the gap itself cannot
//! be recorded.

use super::{
    AgentEvent, AppState, GatewayError, Uuid, WorkflowProviderRoundOutcome, record_durability,
};
use swage_core::secret_masking::{REDACTED_SECRET, mask_json_strings, mask_record_text, mask_text};
use swage_protocol::client::provider_account::{
    EffectiveModel, ProviderCaptureError, ProviderCaptureErrorKind, ProviderReasoningCapture,
    ProviderRequestCapture, ProviderResponseCapture,
};

pub(crate) fn append_provider_visible_request(
    report_json: &mut serde_json::Value,
    round: usize,
    request: serde_json::Value,
) {
    captures(report_json, "requests").push(capture_value(ProviderRequestCapture {
        round,
        attempt_id: None,
        request,
    }));
}

pub(crate) fn append_provider_visible_capture_error(
    report_json: &mut serde_json::Value,
    round: usize,
) {
    captures(report_json, "capture_errors").push(capture_value(ProviderCaptureError {
        round,
        kind: ProviderCaptureErrorKind::SecretRedactionUnavailable,
    }));
}

pub(crate) fn append_provider_visible_response(
    report_json: &mut serde_json::Value,
    round: usize,
    witness: swage_core::ProviderResponseWitness,
) {
    captures(report_json, "responses")
        .push(capture_value(ProviderResponseCapture { round, witness }));
}

pub(crate) async fn redact_provider_visible_request(
    state: &AppState,
    mut request: serde_json::Value,
) -> Result<serde_json::Value, swage_core::StorageError> {
    let secret_values = known_secret_values(state).await?;
    if !secret_values.is_empty() {
        mask_json_strings(&mut request, &secret_values);
    }
    Ok(request)
}

/// Apply a provider diagnostic event to its durable context report. Both the
/// ordinary and delegated turn paths use this seam so request redaction cannot
/// drift from response and reasoning capture.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ProviderSnapshotCapturePath {
    Ordinary,
    Delegated,
}

pub(crate) async fn apply_provider_snapshot_event(
    state: &AppState,
    report_json: &mut serde_json::Value,
    event: AgentEvent,
    capture_path: ProviderSnapshotCapturePath,
) {
    let turn_id = match &event {
        AgentEvent::ProviderRequestPrepared { turn_id, .. }
        | AgentEvent::ProviderResponseCaptured { turn_id, .. }
        | AgentEvent::ProviderReasoningCaptured { turn_id, .. }
        | AgentEvent::RuntimeModelServed { turn_id, .. }
        | AgentEvent::ProviderAttempt { turn_id, .. } => *turn_id,
        _ => return,
    };
    match event {
        AgentEvent::RuntimeModelServed { model, .. } => {
            let models = captures(report_json, "runtime_serving_models");
            let model = capture_value(model);
            if !models.contains(&model) {
                models.push(model);
            }
        }
        AgentEvent::ProviderAttempt { mut record, .. } => {
            // Adapter previews precede wrapper admission. The transport's
            // pre-dispatch record is joined by the attempt's own ID.
            if state.provider_calls.is_some()
                && record.outcome
                    != swage_protocol::client::context::ProviderAttemptOutcome::NotSent
            {
                match crate::plugin::provider_wrapper::leaving_request(
                    state.storage.as_ref(),
                    &record.id,
                )
                .await
                {
                    Ok(Some(leaving)) => {
                        let mut request = record
                            .request
                            .take()
                            .filter(serde_json::Value::is_object)
                            .unwrap_or_else(|| serde_json::json!({}));
                        request["body"] = leaving["body"].clone();
                        request["headers"] = leaving["headers"].clone();
                        record.request = Some(request);
                    }
                    Ok(None) => record.request = None,
                    Err(error) => {
                        tracing::warn!(%error, attempt_id = %record.id, "wrapped provider request capture could not be loaded");
                        record.request = None;
                        append_provider_visible_capture_error(report_json, record.round);
                    }
                }
            }
            // Even a settlement with no request can name a model supplied
            // by the provider.
            let secrets = known_secret_values(state).await.ok();
            if let Some(values) = &secrets {
                mask_record_text(&mut record.model_id, values);
            } else {
                record.model_id = REDACTED_SECRET.into();
            }
            if secrets.is_none() && (record.request.is_some() || record.destination.is_some()) {
                append_provider_visible_capture_error(report_json, record.round);
            }
            if let Some(destination) = &mut record.destination {
                if let Some(secrets) = &secrets {
                    mask_text(&mut destination.url, secrets);
                } else {
                    record.destination = None;
                }
            }
            if let Some(mut request) = record.request.take() {
                record.request = match &secrets {
                    Some(secrets) => {
                        mask_json_strings(&mut request, secrets);
                        Some(request)
                    }
                    // A settlement carries the request its attempt left
                    // with: what was redacted when it left still stands.
                    None => recorded_attempt_request(report_json, &record.id),
                };
                // The Messages adapter can lower max_tokens between attempts.
                // Take the value of each newly sent request, keeping the
                // launch source when the adapter sent what was resolved.
                if record.ended_at_ms.is_none()
                    && record.provider == "anthropic"
                    && let Some(tokens) = record
                        .request
                        .as_ref()
                        .and_then(|request| request.pointer("/body/max_tokens"))
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|tokens| u32::try_from(tokens).ok())
                    && report_json["provider_visible"]["output_limit"]["tokens"] != tokens
                {
                    record_output_limit_snapshot(
                        report_json,
                        swage_core::ResolvedOutputLimit {
                            tokens,
                            source: swage_core::OutputLimitSource::Adapter,
                        },
                    );
                }
                let capture = ProviderRequestCapture {
                    round: record.round,
                    attempt_id: Some(record.id.clone()),
                    request: record.request.clone().unwrap_or_default(),
                };
                let requests = captures(report_json, "requests");
                // Replace the provisional pre-stream snapshot with concrete
                // attempts. Settlements update the same entry in place.
                requests.retain(|entry| {
                    entry["round"].as_u64() != Some(record.round as u64)
                        || !entry["attempt_id"].is_null()
                });
                let capture = capture_value(capture);
                if let Some(previous) = requests
                    .iter_mut()
                    .find(|entry| entry["attempt_id"].as_str() == Some(record.id.as_str()))
                {
                    *previous = capture;
                } else {
                    requests.push(capture);
                }
            }
            if let Some(error) = &mut record.error {
                match &secrets {
                    Some(secrets) => {
                        mask_text(error, secrets);
                    }
                    None => {
                        *error =
                            "Error detail omitted because secret redaction was unavailable".into();
                    }
                }
            }
            let value = serde_json::to_value(&record).expect("attempt serialises");
            let attempts = report_json
                .as_object_mut()
                .expect("context report is an object")
                .entry("provider_attempts")
                .or_insert_with(|| serde_json::json!([]))
                .as_array_mut()
                .expect("provider attempts is an array");
            if let Some(previous) = attempts.iter_mut().find(|a| a["id"] == record.id) {
                *previous = value;
            } else {
                attempts.push(value);
            }
        }
        AgentEvent::ProviderRequestPrepared { round, request, .. } => {
            match redact_provider_visible_request(state, request).await {
                Ok(request) => append_provider_visible_request(report_json, round, request),
                Err(error) => {
                    match capture_path {
                        ProviderSnapshotCapturePath::Ordinary => tracing::error!(
                            turn_id = %turn_id,
                            round,
                            error = %error,
                            "provider-visible request capture omitted because secret redaction was unavailable"
                        ),
                        ProviderSnapshotCapturePath::Delegated => tracing::error!(
                            turn_id = %turn_id,
                            round,
                            error = %error,
                            "delegated provider-visible request capture omitted because secret redaction was unavailable"
                        ),
                    }
                    append_provider_visible_capture_error(report_json, round);
                }
            }
        }
        AgentEvent::ProviderResponseCaptured {
            round, mut witness, ..
        } => {
            if witness.stop_reason.is_some() || witness.model.is_some() {
                match known_secret_values(state).await {
                    Ok(secrets) => {
                        for text in witness.stop_reason.iter_mut().chain(&mut witness.model) {
                            mask_text(text, &secrets);
                        }
                    }
                    Err(_) => {
                        witness.stop_reason = None;
                        witness.model = None;
                        append_provider_visible_capture_error(report_json, round);
                    }
                }
            }
            append_provider_visible_response(report_json, round, witness);
        }
        AgentEvent::ProviderReasoningCaptured {
            round,
            content,
            details,
            ..
        } => {
            append_provider_visible_reasoning(report_json, round, content, details);
        }
        _ => unreachable!("non-provider event returned above"),
    }
}

/// The redacted request already recorded for attempt `id`, if any.
fn recorded_attempt_request(
    report_json: &serde_json::Value,
    id: &str,
) -> Option<serde_json::Value> {
    report_json["provider_attempts"]
        .as_array()?
        .iter()
        .find(|attempt| attempt["id"] == id)
        .map(|attempt| attempt["request"].clone())
        .filter(|request| !request.is_null())
}

pub(super) async fn known_secret_values(
    state: &AppState,
) -> Result<Vec<String>, swage_core::StorageError> {
    registered_secret_values(&state.secret_manager).await
}

/// Every registered secret's value, longest first so that a value containing
/// another is masked whole (`SecretManager::known_values`).
pub(crate) async fn registered_secret_values(
    secret_manager: &crate::secret::SecretManager,
) -> Result<Vec<String>, swage_core::StorageError> {
    let values = secret_manager
        .known_values()
        .await
        .map_err(|error| match error {
            GatewayError::Storage(storage) => storage,
            other => swage_core::StorageError::Corruption {
                message: format!("secret redaction set could not be read: {other}"),
            },
        })?;
    Ok(values)
}

pub(crate) fn append_provider_visible_reasoning(
    report_json: &mut serde_json::Value,
    round: usize,
    content: String,
    details: Option<serde_json::Value>,
) {
    let entries = captures(report_json, "reasoning");
    if details.is_none()
        && let Some(last) = entries.last_mut()
        && last["round"].as_u64() == Some(round as u64)
        && last["details"].is_null()
        && let Some(existing) = last["content"].as_str()
    {
        let mut combined = String::with_capacity(existing.len() + content.len());
        combined.push_str(existing);
        combined.push_str(&content);
        last["content"] = serde_json::Value::String(combined);
        return;
    }
    entries.push(capture_value(ProviderReasoningCapture {
        round,
        content,
        details,
    }));
}

fn normalise_report_object(report_json: &mut serde_json::Value) {
    if !report_json.is_object() {
        let previous = std::mem::replace(report_json, serde_json::json!({}));
        report_json["assembly_report"] = previous;
    }
}

/// Update one member at a time so a capture keeps its neighbours intact.
fn provider_visible(report_json: &mut serde_json::Value) -> &mut serde_json::Value {
    normalise_report_object(report_json);
    let summary = &mut report_json["provider_visible"];
    if !summary.is_object() {
        *summary = serde_json::json!({});
    }
    summary
}

fn captures<'a>(
    report_json: &'a mut serde_json::Value,
    name: &str,
) -> &'a mut Vec<serde_json::Value> {
    let field = &mut provider_visible(report_json)[name];
    if !field.is_array() {
        *field = serde_json::json!([]);
    }
    field
        .as_array_mut()
        .expect("provider captures are an array")
}

fn capture_value(value: impl serde::Serialize) -> serde_json::Value {
    serde_json::to_value(value).expect("provider capture serialises")
}

/// Open the record for a provider request that has just gone out.
///
/// The row's start time with no settlement is what tells an outstanding
/// provider request from a tool loop that is making progress, so it is
/// written when the request leaves rather than when the round ends.
/// Reconstructive record (record_durability.rs): losing it degrades the
/// trail's account of the round without falsifying the turn, so the gap is
/// named rather than swallowed, and a gap that cannot itself be recorded
/// escalates.
pub(super) async fn open_provider_round_record(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    round: usize,
    record_integrity_lost: &mut Option<String>,
) {
    let outcome = match serde_json::to_value(WorkflowProviderRoundOutcome::Outstanding) {
        Ok(outcome) => outcome,
        Err(error) => {
            record_integrity_lost.get_or_insert(format!(
                "provider round outcome could not be serialised: {error}"
            ));
            return;
        }
    };
    if let Err(error) = state
        .storage
        .open_provider_round(turn_id, round as i64, outcome)
        .await
    {
        tracing::warn!(error = %error, round, "failed to record provider round start");
        if let Err(audit_error) = record_durability::record_reconstruction_gap(
            state.storage.as_ref(),
            Some(session_id),
            turn_id,
            "provider_round",
            &error,
        )
        .await
        {
            record_integrity_lost.get_or_insert(format!(
                "provider round record lost and the loss could not be recorded: {audit_error}"
            ));
        }
    }
}

/// Settle the record for a provider round that has ended, with what came
/// back. Same reconstructive class and escalation as the opening record.
pub(super) async fn settle_provider_round_record(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    round: usize,
    outcome: WorkflowProviderRoundOutcome,
    record_integrity_lost: &mut Option<String>,
) {
    let outcome = match serde_json::to_value(outcome) {
        Ok(outcome) => outcome,
        Err(error) => {
            record_integrity_lost.get_or_insert(format!(
                "provider round outcome could not be serialised: {error}"
            ));
            return;
        }
    };
    if let Err(error) = state
        .storage
        .settle_provider_round(turn_id, round as i64, outcome)
        .await
    {
        tracing::warn!(error = %error, round, "failed to record provider round outcome");
        if let Err(audit_error) = record_durability::record_reconstruction_gap(
            state.storage.as_ref(),
            Some(session_id),
            turn_id,
            "provider_round",
            &error,
        )
        .await
        {
            record_integrity_lost.get_or_insert(format!(
                "provider round record lost and the loss could not be recorded: {audit_error}"
            ));
        }
    }
}

/// Record the resolved effort beside the effective model in the turn's
/// provider-visible snapshot: what was asked, what is sent, and any clamp.
pub(super) fn record_effort_snapshot(
    report_json: &mut serde_json::Value,
    resolved: &swage_core::ResolvedEffort,
) {
    provider_visible(report_json)["effort"] = capture_value(resolved);
}

/// Record that the turn's model was offered no tools because it takes
/// none, with where that answer comes from and why.
pub(super) fn record_tools_withheld_snapshot(
    report_json: &mut serde_json::Value,
    supports_tools: &swage_protocol::plugin::isolate::ModelAnswer,
) {
    provider_visible(report_json)["tools_withheld"] = capture_value(supports_tools);
}

/// Record the output limit the turn's request carries beside the effort:
/// the tokens sent and which source named them. Absent from the snapshot
/// when no source declared one — the adapter's protocol floor then applies,
/// and the per-round request record shows what went on the wire.
pub(super) fn record_output_limit_snapshot(
    report_json: &mut serde_json::Value,
    resolved: swage_core::ResolvedOutputLimit,
) {
    provider_visible(report_json)["output_limit"] = capture_value(resolved);
}

pub(super) fn record_effective_model_snapshot(
    report_json: &mut serde_json::Value,
    catalogue_entry: &str,
    model: &swage_config::ModelEndpointConfig,
    source: &str,
) {
    provider_visible(report_json)["effective_model"] = capture_value(EffectiveModel {
        catalogue_entry: catalogue_entry.to_owned(),
        model_id: model.model_id.clone(),
        provider_id: model.provider_id.clone(),
        source: source.to_owned(),
    });
}

/// Mask every registered secret value in the texts an assembly report
/// carries: each element's full text and the provider data a succession
/// pass recorded. When the secrets cannot be read, those texts are withheld
/// and a warning says so.
pub(crate) async fn redact_report_texts(
    state: &AppState,
    report: &mut swage_protocol::client::context::AssemblyReport,
) {
    fn visit(
        elements: &mut [swage_protocol::client::context::ElementReport],
        secrets: Option<&[String]>,
    ) {
        for element in elements {
            if let Some(secrets) = secrets {
                if let Some(text) = &mut element.full_text {
                    mask_text(text, secrets);
                }
            } else {
                element.full_text = None;
            }
            if let Some(nested) = &mut element.named_assembly {
                visit(&mut nested.child_elements, secrets);
            }
        }
    }
    let secrets = known_secret_values(state).await.ok();
    visit(&mut report.elements, secrets.as_deref());
    let redact = |text: &mut String| match &secrets {
        Some(secrets) => {
            mask_record_text(text, secrets);
        }
        None => *text = REDACTED_SECRET.into(),
    };
    if let Some(opening) = &mut report.opening {
        opening.told.iter_mut().for_each(redact);
    }
    for record in &mut report.compaction_applied {
        record.failure_reason.iter_mut().for_each(redact);
        for call in &mut record.calls {
            redact(&mut call.model);
            call.failure_reason.iter_mut().for_each(redact);
            match &secrets {
                Some(secrets) => {
                    if let Some(request) = &mut call.request {
                        mask_json_strings(request, secrets);
                    }
                    call.response.iter_mut().for_each(redact);
                    call.provider_stop_reason.iter_mut().for_each(redact);
                }
                None => {
                    call.request = None;
                    call.response = None;
                    call.provider_stop_reason = None;
                }
            }
        }
    }
    if secrets.is_none() {
        report.warnings.push(
            "Element and succession text capture omitted because secret redaction was unavailable"
                .into(),
        );
    }
}

#[cfg(test)]
mod attempt_tests;
#[cfg(test)]
mod capture_tests;
