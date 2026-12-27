use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chrono::Utc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use swage_core::GatewayError;
use swage_storage::{
    Attachment, AttachmentKind, AttachmentScopeKind, AttachmentStatus, BackgroundJob,
    BackgroundJobKind, NewAttachment, NewBackgroundJob,
};

use crate::state::AppState;

const ATTACHMENT_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

pub use swage_protocol::client::material::{
    AttachmentListResponse, AttachmentResponse, BackgroundJobResponse, CreateAttachmentRequest,
    QueuedAttachmentResponse,
};

pub async fn create_attachment(
    state: &AppState,
    request: CreateAttachmentRequest,
) -> Result<QueuedAttachmentResponse, GatewayError> {
    if request.filename.trim().is_empty() {
        return Err(GatewayError::ValidationError(
            "attachment filename must not be empty".into(),
        ));
    }
    if request.mime_type.trim().is_empty() {
        return Err(GatewayError::ValidationError(
            "attachment mime_type must not be empty".into(),
        ));
    }
    let scope_kind = request
        .scope_kind
        .parse::<AttachmentScopeKind>()
        .map_err(GatewayError::ValidationError)?;
    let capabilities = match scope_kind {
        AttachmentScopeKind::Session => {
            let session_id = request.session_id.ok_or_else(|| {
                GatewayError::ValidationError("session attachments require session_id".into())
            })?;
            if request.topic_id.is_some() {
                return Err(GatewayError::ValidationError(
                    "session attachments must not set topic_id".into(),
                ));
            }
            let session = state
                .storage
                .get_session(session_id)
                .await?
                .ok_or(GatewayError::ConversationNotFound { id: session_id })?;
            // Every adapter carries a document as text, so only an image
            // waits on the model the conversation's next turn would use: a
            // conversation whose model has gone still takes a document.
            if is_image_mime_type(&request.mime_type) {
                session_turn_capabilities(state, &session).await?
            } else {
                crate::capabilities::WorkflowCapabilities::default()
            }
        }
        AttachmentScopeKind::Topic => {
            let topic_id = request.topic_id.ok_or_else(|| {
                GatewayError::ValidationError("topic attachments require topic_id".into())
            })?;
            if request.session_id.is_some() {
                return Err(GatewayError::ValidationError(
                    "topic attachments must not set session_id".into(),
                ));
            }
            state.topic_store.get(topic_id).await?.ok_or_else(|| {
                GatewayError::ValidationError(format!("topic {topic_id} not found"))
            })?;
            // Any of the topic's conversations may use the attachment, so it
            // is judged by what the configured provider's adapter carries.
            state.default_workflow_capabilities()
        }
    };
    let bytes = BASE64
        .decode(request.content_base64.trim())
        .map_err(|error| {
            GatewayError::ValidationError(format!("invalid content_base64: {error}"))
        })?;
    if bytes.is_empty() {
        return Err(GatewayError::ValidationError(
            "attachment content must not be empty".into(),
        ));
    }
    let kind = classify_attachment_kind(&request.mime_type, &capabilities)?;
    let attachment_id = Uuid::new_v4();
    let job_id = Uuid::new_v4();
    let (attachment, job) = state
        .storage
        .queue_attachment_ingestion(
            NewAttachment {
                id: attachment_id,
                scope_kind,
                session_id: request.session_id,
                topic_id: request.topic_id,
                kind,
                filename: request.filename,
                mime_type: request.mime_type,
                bytes,
            },
            NewBackgroundJob {
                id: job_id,
                kind: BackgroundJobKind::AttachmentIngestion,
                attachment_id: Some(attachment_id),
                payload: serde_json::json!({ "attachment_id": attachment_id }),
            },
        )
        .await?;
    Ok(QueuedAttachmentResponse {
        attachment: map_attachment(state, attachment).await?,
        job: map_job(job),
    })
}

pub async fn list_session_attachments(
    state: &AppState,
    session_id: Uuid,
) -> Result<AttachmentListResponse, GatewayError> {
    state
        .storage
        .get_session(session_id)
        .await?
        .ok_or(GatewayError::ConversationNotFound { id: session_id })?;
    let attachments = state
        .storage
        .list_attachments_by_session(session_id)
        .await?;
    Ok(AttachmentListResponse {
        attachments: map_attachments(state, attachments).await?,
    })
}

pub async fn list_topic_attachments(
    state: &AppState,
    topic_id: Uuid,
) -> Result<AttachmentListResponse, GatewayError> {
    state
        .topic_store
        .get(topic_id)
        .await?
        .ok_or_else(|| GatewayError::ValidationError(format!("topic {topic_id} not found")))?;
    let attachments = state.storage.list_attachments_by_topic(topic_id).await?;
    Ok(AttachmentListResponse {
        attachments: map_attachments(state, attachments).await?,
    })
}

pub async fn get_background_job(
    state: &AppState,
    job_id: Uuid,
) -> Result<BackgroundJobResponse, GatewayError> {
    let job = state
        .storage
        .get_background_job(job_id)
        .await?
        .ok_or_else(|| {
            GatewayError::ValidationError(format!("background job {job_id} not found"))
        })?;
    Ok(map_job(job))
}

pub async fn retry_background_job(
    state: &AppState,
    job_id: Uuid,
) -> Result<BackgroundJobResponse, GatewayError> {
    let retried = state.storage.retry_background_job(job_id).await?;
    if let Some(attachment_id) = retried.attachment_id {
        let _ = state
            .storage
            .update_attachment_ingestion(attachment_id, AttachmentStatus::Pending)
            .await?;
    }
    Ok(map_job(retried))
}

pub async fn tick_once(state: &AppState) -> Result<usize, GatewayError> {
    let jobs = state.storage.list_runnable_background_jobs().await?;
    let mut processed = 0;
    for job in jobs {
        let job = state.storage.mark_background_job_running(job.id).await?;
        process_attachment_job(state, &job).await?;
        processed += 1;
    }
    Ok(processed)
}

pub fn spawn_ingestion_loop(state: AppState) -> JoinHandle<()> {
    spawn_ingestion_loop_until_cancelled(state, CancellationToken::new())
}

pub fn spawn_ingestion_loop_until_cancelled(
    state: AppState,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    crate::background_loop::spawn_periodic_loop(
        ATTACHMENT_POLL_INTERVAL,
        shutdown,
        "attachment ingestion tick failed",
        move || {
            let state = state.clone();
            async move {
                tick_once(&state).await?;
                Ok(())
            }
        },
    )
}

/// What the next turn in `session` can be given: the model it would use —
/// the one the conversation selected, or its scope's default — as the
/// running configuration serves it now. Asked only of an image.
async fn session_turn_capabilities(
    state: &AppState,
    session: &swage_storage::Session,
) -> Result<crate::capabilities::WorkflowCapabilities, GatewayError> {
    let scope = state
        .topic_store
        .get(session.topic_id)
        .await?
        .ok_or(GatewayError::TopicNotFound {
            id: session.topic_id,
        })?
        .location();
    let (mut config, _) = crate::turn::resolve_turn_admission_config(
        state,
        &scope,
        session,
        None,
        &crate::work_behind::Behind::NOTHING,
    )
    .await?;
    crate::turn::restore_session_model(state, &mut config, session).await?;
    let config =
        crate::turn::conversation_model_config(config, session, crate::turn::ModelUse::Image)?;
    Ok(crate::capabilities::WorkflowCapabilities::for_config(
        &config,
    ))
}

fn is_image_mime_type(mime_type: &str) -> bool {
    matches!(mime_type, "image/png" | "image/jpeg")
}

fn classify_attachment_kind(
    mime_type: &str,
    capabilities: &crate::capabilities::WorkflowCapabilities,
) -> Result<AttachmentKind, GatewayError> {
    match mime_type {
        "text/plain" | "text/markdown" => {
            if !capabilities.text {
                return Err(GatewayError::ValidationError(
                    "text ingestion is unavailable for the configured provider".into(),
                ));
            }
            Ok(AttachmentKind::Document)
        }
        mime_type if is_image_mime_type(mime_type) => {
            if !capabilities.vision() {
                return Err(GatewayError::ValidationError(
                    "vision ingestion is unavailable: the model this attachment would be given to reads no images".into(),
                ));
            }
            Ok(AttachmentKind::Image)
        }
        other => Err(GatewayError::ValidationError(format!(
            "unsupported attachment mime type: {other}"
        ))),
    }
}

async fn process_attachment_job(state: &AppState, job: &BackgroundJob) -> Result<(), GatewayError> {
    let Some(attachment_id) = job.attachment_id else {
        state
            .storage
            .fail_background_job(job.id, "attachment ingestion job is missing attachment_id")
            .await?;
        return Ok(());
    };
    let attachment = state
        .storage
        .get_attachment(attachment_id)
        .await?
        .ok_or_else(|| {
            GatewayError::ValidationError(format!("attachment {attachment_id} not found"))
        })?;
    match ingest_attachment_markdown(&attachment) {
        Ok(markdown) => {
            let _ = state
                .storage
                .update_attachment_ingestion(attachment.id, AttachmentStatus::Ready)
                .await?;
            if let Some(markdown) = markdown.as_deref() {
                let _ = crate::material::ensure_attachment_material(state, &attachment, markdown)
                    .await?;
            }
            let result = serde_json::json!({
                "attachment_id": attachment.id,
                "status": "ready",
                "completed_at": Utc::now(),
            });
            let _ = state
                .storage
                .complete_background_job(job.id, Some(&result))
                .await?;
        }
        Err(error) => {
            let _ = state
                .storage
                .update_attachment_ingestion(attachment.id, AttachmentStatus::Failed)
                .await?;
            let _ = state.storage.fail_background_job(job.id, &error).await?;
        }
    }
    Ok(())
}

fn ingest_attachment_markdown(attachment: &Attachment) -> Result<Option<String>, String> {
    match attachment.kind {
        AttachmentKind::Document => match attachment.mime_type.as_str() {
            "text/plain" | "text/markdown" => String::from_utf8(attachment.bytes.clone())
                .map(Some)
                .map_err(|error| format!("document attachment is not valid UTF-8: {error}")),
            other => Err(format!(
                "document attachment mime type is not ingestible: {other}"
            )),
        },
        AttachmentKind::Image => Ok(Some(format!(
            "![{}](attachment://{})",
            attachment.filename, attachment.id
        ))),
    }
}

async fn map_attachments(
    state: &AppState,
    attachments: Vec<Attachment>,
) -> Result<Vec<AttachmentResponse>, GatewayError> {
    let mut responses = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        responses.push(map_attachment(state, attachment).await?);
    }
    Ok(responses)
}

async fn map_attachment(
    state: &AppState,
    attachment: Attachment,
) -> Result<AttachmentResponse, GatewayError> {
    let ingested_markdown = if matches!(attachment.status, AttachmentStatus::Ready) {
        state
            .storage
            .get_material_by_source_attachment(attachment.id)
            .await?
            .map(|material| material.content_text)
    } else {
        None
    };
    Ok(AttachmentResponse {
        id: attachment.id,
        scope_kind: attachment.scope_kind.to_string(),
        session_id: attachment.session_id,
        topic_id: attachment.topic_id,
        kind: attachment.kind.to_string(),
        status: attachment.status.to_string(),
        filename: attachment.filename,
        mime_type: attachment.mime_type,
        byte_count: attachment.byte_count,
        ingested_markdown,
        created_at: attachment.created_at,
        updated_at: attachment.updated_at,
    })
}

fn map_job(job: BackgroundJob) -> BackgroundJobResponse {
    BackgroundJobResponse {
        id: job.id,
        kind: job.kind.to_string(),
        state: job.state.to_string(),
        attachment_id: job.attachment_id,
        result: job.result,
        error_message: job.error_message,
        attempt_count: job.attempt_count,
        created_at: job.created_at,
        updated_at: job.updated_at,
        started_at: job.started_at,
        completed_at: job.completed_at,
    }
}
