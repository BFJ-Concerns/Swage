//! Material and attachment HTTP contracts.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct CreateAttachmentRequest {
    pub scope_kind: String,
    pub session_id: Option<Uuid>,
    pub topic_id: Option<Uuid>,
    pub filename: String,
    pub mime_type: String,
    pub content_base64: String,
}
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct AttachmentResponse {
    pub id: Uuid,
    pub scope_kind: String,
    pub session_id: Option<Uuid>,
    pub topic_id: Option<Uuid>,
    pub kind: String,
    pub status: String,
    pub filename: String,
    pub mime_type: String,
    #[ts(type = "number")]
    pub byte_count: i64,
    pub ingested_markdown: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct AttachmentListResponse {
    pub attachments: Vec<AttachmentResponse>,
}
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct BackgroundJobResponse {
    pub id: Uuid,
    pub kind: String,
    pub state: String,
    pub attachment_id: Option<Uuid>,
    #[ts(optional, type = "unknown")]
    pub result: Option<serde_json::Value>,
    pub error_message: Option<String>,
    #[ts(type = "number")]
    pub attempt_count: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
}
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct QueuedAttachmentResponse {
    pub attachment: AttachmentResponse,
    pub job: BackgroundJobResponse,
}

/// Text attached to a conversation or a topic for its turns to read. The text
/// itself is kept, so a later change to the file it came from is not in it.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct CreateMaterialRequest {
    /// `session`, with `session_id`, for one conversation, or `topic`, with
    /// `topic_id`, for every conversation in a topic.
    pub scope_kind: String,
    pub session_id: Option<Uuid>,
    pub topic_id: Option<Uuid>,
    pub title: String,
    pub relative_path: String,
    pub mime_type: Option<String>,
    pub content_text: String,
}
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct PromoteMaterialRequest {
    pub scope_kind: String,
    pub session_id: Option<Uuid>,
    pub topic_id: Option<Uuid>,
    pub relative_path: String,
}
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct MaterialResponse {
    pub id: Uuid,
    pub scope_kind: String,
    pub session_id: Option<Uuid>,
    pub topic_id: Option<Uuid>,
    pub source_kind: String,
    pub source_attachment_id: Option<Uuid>,
    pub status: String,
    pub title: String,
    pub relative_path: String,
    pub absolute_path: String,
    pub mime_type: String,
    pub content_text: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub archived_at: Option<DateTime<Utc>>,
}
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct MaterialListResponse {
    pub materials: Vec<MaterialResponse>,
}
/// A material as a list of what is attached names it, without its text.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
pub struct MaterialTitle {
    pub id: Uuid,
    pub title: String,
}
/// The reference material attached to a conversation now, oldest first.
/// Material that was removed, or moved to a topic or another conversation,
/// is not in it.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
pub struct AttachedMaterialsResponse {
    pub materials: Vec<MaterialTitle>,
}
