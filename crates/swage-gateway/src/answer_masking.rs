//! Registered secret values masked out of what the gateway answers its
//! clients with: every JSON answer under `/api/` and every frame of a
//! conversation's socket.
//!
//! An answer is masked as a record is, with one difference: a field named as
//! a key (`secret_masking::is_key_field`) keeps its value when the store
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
        ConversationListResponse, ConversationResponse, ConversationThreadDetail, MessageView,
        RecentSessionsResponse, RecentSessionsSource,
    },
    websocket::ServerEvent,
};
use swage_storage::store::SecretStore;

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
    mask_messages(&mut response.messages, secrets);
    for message in &mut response.queued {
        mask_record_text(&mut message.content, secrets);
        swage_storage::mask_message_attachments(&mut message.attachments, secrets);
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
    // Tool arguments and outputs are supplied content, including any
    // identifier-shaped fields they happen to contain.
    let stored_keys = Default::default();
    for message in messages {
        mask_record_text(&mut message.content, secrets);
        if let Some(failure) = &mut message.failure_message {
            mask_record_text(failure, secrets);
        }
        swage_storage::mask_message_attachments(&mut message.attachments, secrets);
        for call in &mut message.tool_calls {
            mask_record_text(&mut call.tool, secrets);
            if let Some(summary) = &mut call.summary {
                mask_record_text(summary, secrets);
            }
            mask_answer(&mut call.arguments, secrets, &stored_keys);
            if let Some(result) = &mut call.result {
                mask_answer(result, secrets, &stored_keys);
            }
        }
    }
}

pub(crate) fn mask_conversation_list(response: &mut ConversationListResponse, secrets: &[String]) {
    for summary in &mut response.conversations {
        for text in summary
            .message_preview
            .iter_mut()
            .chain(&mut summary.opening_message)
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

pub(crate) async fn server_event_text(
    store: &dyn SecretStore,
    mut event: ServerEvent,
) -> Result<String, serde_json::Error> {
    if let ServerEvent::ContextAssembled { report, .. } = &mut event {
        swage_storage::mask_context_report(report, &store.registered_secret_values().current());
        return serde_json::to_string(&event);
    }
    let mut text = serde_json::to_string(&event)?;
    mask_answer_text(store, &mut text).await;
    Ok(text)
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
    let candidates = answer_key_candidates(&answer, &values);
    let keys = if candidates.is_empty() {
        Default::default()
    } else {
        // Without the store's answer no field is taken for a key, so the
        // answer is masked whole rather than sent holding a value.
        store
            .stored_keys_among(candidates)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "answer keys could not be checked against the store");
                Default::default()
            })
    };
    let changed = mask_answer(&mut answer, &values, &keys);
    if changed {
        *text = answer.to_string();
    }
    changed
}
