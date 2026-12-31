//! Registered secret values masked out of what the gateway answers its
//! clients with: every JSON answer under `/api/` and every frame of a
//! conversation's socket. LiveTurn masks the model's words across pieces.
//!
//! Typed answers mask their content before serialisation. For other answers,
//! a field named as a key (`secret_masking::is_key_field`) keeps its value when the store
//! holds that value in one of its own key columns, so a topic named with a
//! registered word still answers with the slug its links use. A field of the
//! same name holding anything else — what a tool printed, what a model or a
//! person wrote — is masked like the rest.

use axum::{
    Extension,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use swage_core::secret_masking::{answer_key_candidates, mask_answer, mask_record_text};
use swage_protocol::client::{
    conversation::{
        ConversationBranchListResponse, ConversationBranchResponse, ConversationCompaction,
        ConversationDetail, ConversationListResponse, ConversationResponse,
        ConversationThreadDetail, MessagePart, MessageView, QueuedMessageView,
        RecentSessionsResponse, RecentSessionsSource, ToolInvocation,
    },
    turn::{SubmitTurnResponse, TurnIsolationView, TurnListResponse, TurnPollResponse},
};
use swage_storage::store::SecretStore;

mod server_event;
mod workflow;

pub(crate) use server_event::{mask_server_event, server_event_text};

/// Marks a response whose content was masked before serialisation.
#[derive(Clone)]
pub(crate) struct MaskedResponse(());

pub(crate) fn typed_response<T: Serialize>(
    store: &dyn SecretStore,
    mut response: T,
    mask_content: impl FnOnce(&mut T, &[String]),
) -> Response {
    let secrets = store.registered_secret_values().current();
    if !secrets.is_empty() {
        mask_content(&mut response, &secrets);
    }
    (Extension(MaskedResponse(())), crate::error::Json(response)).into_response()
}

pub(crate) fn mask_conversation_created(response: &mut ConversationResponse, secrets: &[String]) {
    mask_record_text(&mut response.agent_display_name, secrets);
}

pub(crate) fn mask_active_helper(
    helper: &mut swage_protocol::client::conversation::ActiveHelperView,
    secrets: &[String],
) {
    mask_record_text(&mut helper.target_agent_id, secrets);
    mask_record_text(&mut helper.target_agent_display_name, secrets);
    mask_optional_text(&mut helper.child_name, secrets);
    mask_record_text(&mut helper.task_preview, secrets);
}

pub(crate) fn mask_conversation_detail(response: &mut ConversationDetail, secrets: &[String]) {
    mask_record_text(&mut response.agent_display_name, secrets);
    if let Some(model) = response.inherited_model.as_mut() {
        mask_record_text(&mut model.name, secrets);
        mask_record_text(&mut model.key, secrets);
    }
    if let Some(choice) = response.unmatched_model_choice.as_mut() {
        mask_record_text(choice, secrets);
    }
    mask_messages(&mut response.messages, secrets);
    mask_compactions(&mut response.compactions, secrets);
    for message in &mut response.queued {
        mask_queued_message(message, secrets);
    }
    for helper in &mut response.active_helpers {
        mask_active_helper(helper, secrets);
    }
}

pub(crate) fn mask_conversation_search(
    response: &mut swage_protocol::client::conversation::ConversationSearchResponse,
    secrets: &[String],
) {
    for hit in &mut response.matches {
        mask_record_text(&mut hit.excerpt, secrets);
        mask_record_text(&mut hit.agent_id, secrets);
        mask_optional_text(&mut hit.tool, secrets);
        mask_optional_text(&mut hit.opening_message, secrets);
        mask_optional_text(&mut hit.message_preview, secrets);
        mask_optional_text(&mut hit.call_id, secrets);
    }
}

pub(crate) fn mask_thread_detail(response: &mut ConversationThreadDetail, secrets: &[String]) {
    mask_messages(&mut response.messages, secrets);
    mask_compactions(&mut response.compactions, secrets);
    for message in &mut response.queued {
        mask_queued_message(message, secrets);
    }
    if let Some(branch) = &mut response.branch {
        mask_conversation_branch(branch, secrets);
    }
}

fn mask_compactions(compactions: &mut [ConversationCompaction], secrets: &[String]) {
    for compaction in compactions {
        mask_record_text(&mut compaction.reason, secrets);
        mask_record_text(&mut compaction.summary, secrets);
        mask_optional_text(&mut compaction.account, secrets);
    }
}

pub(crate) fn mask_conversation_branch(
    response: &mut ConversationBranchResponse,
    secrets: &[String],
) {
    if let Some(preview) = &mut response.branched_from_preview {
        mask_record_text(preview, secrets);
    }
}

pub(crate) fn mask_conversation_branches(
    response: &mut ConversationBranchListResponse,
    secrets: &[String],
) {
    for branch in &mut response.branches {
        mask_conversation_branch(branch, secrets);
    }
}

fn mask_messages(messages: &mut [MessageView], secrets: &[String]) {
    for message in messages {
        mask_message(message, secrets);
    }
}

pub(crate) fn mask_message(message: &mut MessageView, secrets: &[String]) {
    mask_record_text(&mut message.content, secrets);
    mask_optional_text(&mut message.submitted_content, secrets);
    mask_optional_text(&mut message.failure_message, secrets);
    mask_optional_text(&mut message.refused_because, secrets);
    if let Some(failure) = &mut message.provider_failure {
        failure.mask(|text| {
            mask_record_text(text, secrets);
        });
    }
    for notice in &mut message.step_failure_notices {
        mask_record_text(notice, secrets);
    }
    swage_storage::mask_message_attachments(&mut message.attachments, secrets);
    let mut text_part_count = 0usize;
    for part in &mut message.parts {
        match part {
            MessagePart::Text { text } => {
                mask_record_text(text, secrets);
                text_part_count += 1;
            }
            MessagePart::Reasoning { text } => {
                mask_record_text(text, secrets);
            }
            MessagePart::SkillsLoaded { names, .. } => {
                for name in names {
                    mask_record_text(name, secrets);
                }
            }
            MessagePart::ToolCall { call } => {
                mask_record_text(&mut call.call_id, secrets);
                mask_optional_text(&mut call.parent_call_id, secrets);
                mask_record_text(&mut call.tool, secrets);
                mask_optional_text(&mut call.summary, secrets);
                mask_payload(&mut call.arguments, secrets);
                mask_admitted_call(&mut call.admitted_as, secrets);
                mask_optional_payload(&mut call.result, secrets);
            }
        }
    }
    // A value registered after the reply was stored can span a tool-call
    // boundary between two text parts. If joining the text parts still holds a
    // secret, collapse the text into one masked passage after the calls so
    // neither fragment is exposed.
    if text_part_count > 1 {
        let mut joined = String::new();
        for part in &message.parts {
            if let MessagePart::Text { text } = part {
                joined.push_str(text);
            }
        }
        if mask_record_text(&mut joined, secrets) {
            message
                .parts
                .retain(|part| !matches!(part, MessagePart::Text { .. }));
            if !joined.is_empty() {
                message.parts.push(MessagePart::Text { text: joined });
            }
        }
    }
}

fn mask_admitted_call(admitted_as: &mut Option<ToolInvocation>, secrets: &[String]) {
    if let Some(call) = admitted_as {
        mask_record_text(&mut call.tool, secrets);
        mask_payload(&mut call.arguments, secrets);
    }
}

fn mask_queued_message(message: &mut QueuedMessageView, secrets: &[String]) {
    mask_record_text(&mut message.content, secrets);
    swage_storage::mask_message_attachments(&mut message.attachments, secrets);
}

pub(crate) fn mask_turn_submission(response: &mut SubmitTurnResponse, secrets: &[String]) {
    if let Some(message) = &mut response.queued {
        mask_queued_message(message, secrets);
    }
}

pub(crate) fn mask_turn_poll(response: &mut TurnPollResponse, secrets: &[String]) {
    mask_optional_text(&mut response.failure_message, secrets);
    mask_optional_text(&mut response.assistant_response, secrets);
    mask_optional_payload(&mut response.structured_output, secrets);
    for model in response.serving_models.iter_mut().flatten() {
        mask_record_text(&mut model.model_id, secrets);
        mask_record_text(&mut model.provider, secrets);
        mask_optional_text(&mut model.provider_id, secrets);
    }
    if let Some(TurnIsolationView::Degraded { reason }) = &mut response.execution_isolation {
        mask_record_text(reason, secrets);
    }
}

pub(crate) fn mask_turn_list(response: &mut TurnListResponse, secrets: &[String]) {
    for turn in &mut response.turns {
        mask_turn_poll(turn, secrets);
    }
}

fn mask_optional_text(text: &mut Option<String>, secrets: &[String]) {
    if let Some(text) = text {
        mask_record_text(text, secrets);
    }
}

fn mask_optional_payload(payload: &mut Option<serde_json::Value>, secrets: &[String]) {
    if let Some(payload) = payload {
        mask_payload(payload, secrets);
    }
}

fn mask_payload(payload: &mut serde_json::Value, secrets: &[String]) {
    // Supplied content has no store-owned keys.
    mask_answer(payload, secrets, &Default::default());
}

/// What a run and its script call a worker's session, which either may have
/// put a stored value into.
pub(crate) fn mask_worker(
    worker: &mut Option<swage_protocol::client::conversation::SessionWorkflowWorker>,
    secrets: &[String],
) {
    if let Some(worker) = worker {
        mask_record_text(&mut worker.run_name, secrets);
        mask_optional_text(&mut worker.run_given, secrets);
        mask_optional_text(&mut worker.label, secrets);
    }
}

pub(crate) fn mask_conversation_list(response: &mut ConversationListResponse, secrets: &[String]) {
    for summary in &mut response.conversations {
        mask_worker(&mut summary.workflow_worker, secrets);
        for text in summary
            .message_preview
            .iter_mut()
            .chain(&mut summary.opening_message)
            .chain(&mut summary.unmatched_model_choice)
        {
            mask_record_text(text, secrets);
        }
    }
}

pub(crate) fn mask_recent_sessions(response: &mut RecentSessionsResponse, secrets: &[String]) {
    for entry in &mut response.entries {
        let source_session = match &mut entry.source {
            RecentSessionsSource::Conversation { session } => Some(&mut **session),
            RecentSessionsSource::Schedule { message, .. } => {
                mask_record_text(message, secrets);
                None
            }
            RecentSessionsSource::WorkflowRun { label, given, .. } => {
                mask_optional_text(label, secrets);
                mask_optional_text(given, secrets);
                None
            }
        };
        for session in source_session.into_iter().chain(&mut entry.automated) {
            mask_record_text(&mut session.topic_name, secrets);
            mask_record_text(&mut session.agent_display_name, secrets);
            mask_worker(&mut session.workflow_worker, secrets);
            for text in session
                .message_preview
                .iter_mut()
                .chain(&mut session.opening_message)
            {
                mask_record_text(text, secrets);
            }
        }
    }
}

/// Mask every registered value in `text`, an answer the gateway is about to
/// send. Returns whether anything was replaced.
pub async fn mask_answer_text(store: &dyn SecretStore, text: &mut String) -> bool {
    let values = store.registered_secret_values().current();
    if values.is_empty() {
        return false;
    }
    let trimmed = text.trim_start();
    let Some(mut answer) = (trimmed.starts_with('{') || trimmed.starts_with('['))
        .then(|| serde_json::from_str::<serde_json::Value>(text).ok())
        .flatten()
    else {
        return mask_record_text(text, &values);
    };
    let keys = confirmed_keys(store, answer_key_candidates(&answer, &values)).await;
    let changed = mask_answer(&mut answer, &values, &keys);
    if changed {
        *text = answer.to_string();
    }
    changed
}

async fn confirmed_keys(
    store: &dyn SecretStore,
    candidates: Vec<String>,
) -> std::collections::HashSet<String> {
    if candidates.is_empty() {
        return Default::default();
    }
    // A matching reference must be confirmed before it can be sent intact.
    store
        .stored_keys_among(candidates)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "answer keys could not be checked against the store");
            Default::default()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_protocol::client::conversation::ToolCallView;
    use uuid::Uuid;

    #[test]
    fn mask_message_redacts_a_secret_split_across_a_tool_call() {
        let call = ToolCallView {
            admitted_as: None,
            execution: None,
            call_id: "call-top-secret-value".into(),
            parent_call_id: Some("parent-top-secret-value".into()),
            tool: "file_list".into(),
            summary: None,
            arguments: serde_json::json!({}),
            result: None,
            status: Some("success".into()),
            duration_ms: Some(1),
            truncated: false,
            total_bytes: None,
            model_replay_truncated: Some(false),
        };
        let mut message = MessageView {
            helper_result: None,
            steer_turn_id: None,
            workflow_run_id: None,
            id: Uuid::new_v4(),
            position: 1,
            client_id: None,
            thread_id: Uuid::new_v4(),
            turn_id: Some(Uuid::new_v4()),
            turn_state: Some(swage_protocol::client::conversation::TurnState::Completed),
            role: "assistant".into(),
            origin: swage_storage::MessageOrigin::Assistant,
            content: "Prefix top-secret-value suffix.".into(),
            submitted_content: None,
            steering_sent_to: None,
            attachments: Vec::new(),
            parts: vec![
                MessagePart::Text {
                    text: "Prefix top-sec".into(),
                },
                MessagePart::ToolCall {
                    call: Box::new(call),
                },
                MessagePart::Text {
                    text: "ret-value suffix.".into(),
                },
            ],
            failure_message: Some("Failed top-secret-value".into()),
            provider_failure: Some(swage_protocol::client::conversation::ProviderFailure {
                key_failure: true,
                stopped_by_plugin: false,
                provider_id: Some("id-top-secret-value".into()),
                model: "model-top-secret-value".into(),
                cause: "Cannot use top-secret-value".into(),
            }),
            refused_because: Some("Refused over top-secret-value".into()),
            step_failure_notices: vec!["Skipped top-secret-value".into()],
            timestamp: chrono::Utc::now(),
        };

        mask_message(&mut message, &["top-secret-value".into()]);

        assert_eq!(message.content, "Prefix [REDACTED_SECRET] suffix.");
        assert_eq!(message.step_failure_notices, ["Skipped [REDACTED_SECRET]"]);
        assert!(
            !serde_json::to_string(&message)
                .unwrap()
                .contains("top-secret-value")
        );
        assert_eq!(message.parts.len(), 2);
        assert!(matches!(message.parts[0], MessagePart::ToolCall { .. }));
        assert!(matches!(
            &message.parts[1],
            MessagePart::Text { text } if text == "Prefix [REDACTED_SECRET] suffix."
        ));
    }
}
