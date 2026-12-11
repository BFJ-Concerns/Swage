//! Registered secret values masked out of what the gateway answers its
//! clients with: every JSON answer under `/api/` and every frame of a
//! conversation's socket.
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
        ConversationBranchListResponse, ConversationBranchResponse, ConversationDetail,
        ConversationListResponse, ConversationResponse, ConversationThreadDetail, MessagePart,
        MessageView, QueuedMessageView, RecentSessionsResponse, RecentSessionsSource,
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

pub(crate) fn mask_conversation_detail(response: &mut ConversationDetail, secrets: &[String]) {
    mask_record_text(&mut response.agent_display_name, secrets);
    if let Some(choice) = response.unmatched_model_choice.as_mut() {
        mask_record_text(choice, secrets);
    }
    mask_messages(&mut response.messages, secrets);
    for message in &mut response.queued {
        mask_queued_message(message, secrets);
    }
}

pub(crate) fn mask_thread_detail(response: &mut ConversationThreadDetail, secrets: &[String]) {
    mask_messages(&mut response.messages, secrets);
    if let Some(branch) = &mut response.branch {
        mask_conversation_branch(branch, secrets);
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

fn mask_message(message: &mut MessageView, secrets: &[String]) {
    mask_record_text(&mut message.content, secrets);
    mask_optional_text(&mut message.submitted_content, secrets);
    mask_optional_text(&mut message.failure_message, secrets);
    swage_storage::mask_message_attachments(&mut message.attachments, secrets);
    for part in &mut message.parts {
        match part {
            MessagePart::Text { text } => {
                mask_record_text(text, secrets);
            }
            MessagePart::ToolCall { call } => {
                mask_record_text(&mut call.tool, secrets);
                mask_optional_text(&mut call.summary, secrets);
                mask_payload(&mut call.arguments, secrets);
                mask_optional_payload(&mut call.result, secrets);
            }
        }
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

pub(crate) fn mask_conversation_list(response: &mut ConversationListResponse, secrets: &[String]) {
    for summary in &mut response.conversations {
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
            RecentSessionsSource::Conversation { session } => Some(session),
            RecentSessionsSource::Schedule { message, .. } => {
                mask_record_text(message, secrets);
                None
            }
            RecentSessionsSource::WorkflowRun { label, .. } => {
                if let Some(label) = label {
                    mask_record_text(label, secrets);
                }
                None
            }
        };
        for session in source_session.into_iter().chain(&mut entry.automated) {
            mask_record_text(&mut session.topic_name, secrets);
            if let Some(preview) = &mut session.message_preview {
                mask_record_text(preview, secrets);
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
