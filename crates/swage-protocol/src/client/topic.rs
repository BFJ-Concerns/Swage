//! Topics and their attached workspaces.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

/// Choose the agent that new sessions start with where none is named for them.
/// Sessions already started keep theirs. Where the chosen agent is later
/// deleted or can no longer be selected, sessions start with the built-in
/// assistant until another is chosen.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct SetDefaultAgentRequest {
    /// The topic the choice is for, which takes any agent that can be selected
    /// in it. Absent or null, the choice is the installation's: sessions in no
    /// topic follow it, and so does every topic without a choice of its own. It
    /// takes a global agent or the built-in assistant.
    pub topic_id: Option<Uuid>,
    /// The `id` of an agent listed as `selectable`. Null clears the choice, so
    /// that a topic follows the installation's and the installation starts
    /// sessions with the built-in assistant.
    pub agent_id: Option<String>,
}

/// Browse folders on the gateway host. An omitted path opens its home directory.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct DirectoryQuery {
    pub path: Option<String>,
    /// Where `path` cannot be opened, list the nearest folder above it that
    /// can be, or the home directory where none can. The listing's own
    /// `path` says which folder it is of.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub nearest: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct DirectoryListing {
    pub path: String,
    pub parent: Option<String>,
    /// Names of the child directories, relative to path, in alphabetical
    /// order whatever their case. Hidden ones are included.
    pub directories: Vec<String>,
}

use super::security_settings::SecuritySettingsResponse;

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct CreateTopicRequest {
    pub name: String,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub description: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct UpdateTopicRequest {
    /// The name people see. The topic's directory keeps its `slug`, whatever
    /// the name.
    pub name: Option<String>,
    pub description: Option<String>,
    /// Replace the topic's tags — the labels whose entries in the surface
    /// library are listed first for the topic's sessions. Absent leaves them
    /// as they are; an empty list clears them.
    pub tags: Option<Vec<String>>,
    /// When supplied with tags, apply only additions and removals since this reading.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags_baseline: Option<Vec<String>>,
}

/// What deleting a topic did besides removing it and its conversations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct TopicDeletionResponse {
    /// How many conversations were deleted with the topic.
    pub conversations_deleted: u32,
    /// Those of them in which work was running, such as a reply being
    /// written or a tool call, and was stopped.
    pub conversations_stopped: Vec<Uuid>,
    /// The workflow runs in the topic that had not ended and were stopped.
    pub workflow_runs_stopped: Vec<Uuid>,
    /// The folders Swage made for those conversations' agents to keep files
    /// in that were removed with them, each by its path. A folder the person
    /// attached to the topic is never one of them.
    pub folders_removed: Vec<String>,
    /// Those of the folders left on the disk, because something else uses
    /// them.
    pub folders_kept: Vec<super::conversation::KeptFolder>,
    /// The schedules that ran in the topic and were deleted with it.
    pub schedules_deleted: Vec<super::conversation::DeletedSchedule>,
    /// What an agent had changed of the models, the voice or a provider and
    /// nobody is left to answer for, where it could not be put back: a
    /// sentence each, saying what stays, why, and where to change it.
    pub changes_kept: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
/// Settings for one topic or the general scope.
pub struct TopicResponse {
    pub id: Uuid,
    pub name: String,
    pub description: String,
    pub slug: String,
    /// Labels whose entries in the surface library are listed first for
    /// this topic's sessions. They grant nothing and add nothing on their own.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub tags: Vec<String>,
    /// Default model selected by the topic's configuration cascade.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub effective_default_model: Option<String>,
    /// Workspace attachments in the topic listing, including their grants and availability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub workspaces: Option<Vec<WorkspaceAttachmentResponse>>,
    /// Why the listing could not read the topic's workspace attachments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub workspaces_error: Option<String>,
    /// The topic's security settings in the listing, as shown in Settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub security: Option<SecuritySettingsResponse>,
    /// Why the listing could not read the topic's security settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub security_error: Option<String>,
    /// Why the topic's default model could not be resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub configuration_error: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct TopicListResponse {
    /// The default topic. Its id addresses its settings and session list.
    /// Sessions started here still omit `topic_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub general: Option<TopicResponse>,
    /// Explicit choices for sessions.
    pub topics: Vec<TopicResponse>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct CreateWorkspaceAttachmentRequest {
    /// The folder's own full path. One that leads to another folder by a link,
    /// at its end or anywhere above, is refused to an agent with the place it
    /// leads to.
    pub path: String,
    pub label: Option<String>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub set_as_default: bool,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub active_session_id: Option<Uuid>,
    /// What the topic's sessions may do in the folder. Left out, they may
    /// read it and change its files; an empty list lets them read it alone.
    #[serde(default = "default_workspace_permissions")]
    #[ts(optional, as = "Option<_>")]
    pub permissions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct UpdateWorkspaceTrustRequest {
    pub is_trusted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
pub struct RelinkWorkspaceAttachmentRequest {
    /// The own full path of the folder the attachment is to point at from now
    /// on. One that leads to another folder by a link is refused to an agent
    /// with the place it leads to.
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct WorkspaceAttachmentResponse {
    pub id: Uuid,
    pub topic_id: Uuid,
    pub label: String,
    pub path: String,
    pub canonical_path: String,
    /// Whether the folder the person attached is not at its path. Agents are
    /// then given nothing there.
    pub is_missing: bool,
    /// The folder the path leads to now, by a link put in its place or above
    /// it since the person attached it. Relinking the attachment to this path
    /// accepts it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub leads_to: Option<String>,
    /// Why the topic listing could not check the path. The attachment is treated as missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub path_error: Option<String>,
    pub is_default: bool,
    pub permissions: Vec<String>,
    pub is_trusted: bool,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct WorkspaceAttachmentListResponse {
    pub workspaces: Vec<WorkspaceAttachmentResponse>,
}

pub fn default_workspace_permissions() -> Vec<String> {
    vec!["read".to_string(), "write".to_string()]
}
