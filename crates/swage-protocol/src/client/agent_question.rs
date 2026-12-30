//! Questions about the work. These carry no authority to approve an action.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct SuggestedAnswer {
    pub label: String,
    pub explanation: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct QuestionWording {
    pub question: String,
    /// The first suggestion is the agent's recommendation. May be empty.
    pub suggestions: Vec<SuggestedAnswer>,
    pub multiple: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PersonAnswer {
    /// Zero-based positions in the version the person saw.
    Choices {
        indices: Vec<u32>,
    },
    Text {
        text: String,
    },
    UseJudgement,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum QuestionProgress {
    Open,
    Unanswered,
    Answered {
        revision: u32,
        wording: QuestionWording,
        answer: PersonAnswer,
        answered_at: DateTime<Utc>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct AgentQuestion {
    pub id: Uuid,
    pub session_id: Uuid,
    pub thread_id: Uuid,
    pub turn_id: Uuid,
    pub agent_id: String,
    pub asked_at: DateTime<Utc>,
    pub revision: u32,
    pub wording: QuestionWording,
    pub waiting: bool,
    pub drafting: bool,
    pub deadline: Option<DateTime<Utc>>,
    pub timed_out: bool,
    pub progress: QuestionProgress,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct AgentQuestions {
    pub questions: Vec<AgentQuestion>,
}

/// Omit the thread for open questions across conversations. A thread includes
/// its past questions so that the conversation can show what was answered.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct AgentQuestionsQuery {
    pub thread_id: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum RespondToQuestion {
    Begin { revision: u32 },
    Discard { revision: u32 },
    Send { revision: u32, answer: PersonAnswer },
}
