//! One board per workflow run. A link always carries the run id too.
//! An address is for display and lookup. Actions name the selected member.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use super::WorkflowRunEventSource;

/// Script-only. The person and the workflow itself belong to every board.
/// A worker is identified by the journal entry that opened it.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BoardSetup {
    pub workers: Vec<BoardWorker>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub specialists: Vec<BoardSpecialist>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub addressed_turns: AddressedTurns,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BoardWorker {
    pub worker_id: Uuid,
    pub address: String,
    pub responsibility: String,
}

/// One request on the board to one specialist, by the ids its event gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpecialistRequest {
    pub post_id: Uuid,
    pub member_id: Uuid,
}

/// Work the script starts when somebody on the board asks for it. What it
/// is briefed with, its model, tools and limits stay in the script.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BoardSpecialist {
    pub address: String,
    pub responsibility: String,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AddressedTurns {
    #[default]
    NextTurn,
    WhenIdle,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
pub struct BoardDirectory {
    pub run_id: Uuid,
    pub addressed_turns: AddressedTurns,
    pub members: Vec<BoardMember>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
pub struct BoardMember {
    pub id: Uuid,
    pub address: String,
    pub responsibility: String,
    pub role: BoardRole,
    /// False once a worker has been closed; kept so earlier posts still name it.
    pub available: bool,
    /// True where a worker given a turn now could not post here, and so could
    /// not answer a question. By the settings in force when this was read.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, as = "Option<_>")]
    pub cannot_post: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BoardRole {
    Operator,
    Workflow,
    Worker {
        worker_id: Uuid,
    },
    /// Selecting this role requests new work under the script's limits.
    Specialist,
}

/// Reuse request_id only to retry this send. The gateway supplies the
/// author and snapshots followers together with these explicit targets.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct BoardPostRequest {
    pub request_id: Uuid,
    pub destination: BoardDestination,
    pub body: String,
    pub addressed: Vec<BoardTarget>,
    pub reply_to: Option<Uuid>,
    /// Explicitly settle the author's part of a particular request.
    pub answers: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BoardDestination {
    Open {
        title: String,
    },
    Discussion {
        discussion_id: Uuid,
    },
    /// Exactly one addressee. A link to a discussion leaves this private.
    Direct,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BoardTarget {
    Mention { member_id: Uuid },
    Question { member_id: Uuid },
    Specialist { member_id: Uuid, task: String },
}

/// An opening post's id is the discussion id. Decisions and evidence
/// cite (run_id, id), so the original remains available in both directions.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
pub struct BoardPost {
    pub run_id: Uuid,
    pub id: Uuid,
    #[ts(type = "number")]
    pub seq: u64,
    pub author_id: Uuid,
    /// Who acted, including an agent acting for the person.
    pub source: WorkflowRunEventSource,
    pub posted_at: DateTime<Utc>,
    pub post: BoardPostRequest,
    /// The length of the findings kept beside a specialist's short answer.
    /// Read them by this post's id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number | null")]
    pub findings_chars: Option<u64>,
}

/// What a specialist found, whole. It outlives the work and the run.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
pub struct BoardFindings {
    pub run_id: Uuid,
    pub post_id: Uuid,
    pub body: String,
}

/// One per (run, post, member). Answering and delivery are separate facts.
/// Looking at progress consumes nothing.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct BoardDelivery {
    pub run_id: Uuid,
    pub post_id: Uuid,
    pub member_id: Uuid,
    pub reason: BoardDeliveryReason,
    pub delivery: BoardDeliveryState,
    pub answer_post_id: Option<Uuid>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BoardDeliveryReason {
    Following,
    Mention,
    Direct,
    Question,
    Specialist,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BoardDeliveryState {
    Waiting,
    /// The work a specialist was asked for has begun. A specialist may do it
    /// itself, and its work begins with it. Where it hands the work straight
    /// to an agent, the request is still waiting until that agent has a place
    /// among those the run works with at once.
    Working {
        since: DateTime<Utc>,
    },
    Inbox {
        at: DateTime<Utc>,
    },
    /// Evidence comes from the actual request, including tool results.
    Sent {
        turn_id: Uuid,
        notice_only: bool,
        /// True when the turn that carried this post failed or was interrupted.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[ts(optional, as = "Option<_>")]
        turn_failed: bool,
    },
    Missed {
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
pub struct BoardFollower {
    pub discussion_id: Uuid,
    pub member_id: Uuid,
}

/// A consistent view of the public discussions and their delivery records.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
pub struct WorkflowBoard {
    pub directory: BoardDirectory,
    pub ended: bool,
    pub posts: Vec<BoardPost>,
    pub followers: Vec<BoardFollower>,
    pub deliveries: Vec<BoardDelivery>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BoardFollowRequest {
    pub discussion_id: Uuid,
    pub following: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
pub struct BoardReceipt {
    pub post: BoardPost,
    pub already_sent: bool,
    pub goes_to: Vec<String>,
    pub following: bool,
    pub addressed_turns: AddressedTurns,
    pub deliveries: Vec<BoardDelivery>,
}
