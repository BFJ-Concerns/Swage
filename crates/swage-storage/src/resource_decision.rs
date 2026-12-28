//! The record of what was decided about something a run may use.
//!
//! Every decision is one `resource_decided` event of this one shape, whoever
//! decides it: a command's `needs`, a file tool's folder, a site the browser
//! opens, a review of a tool's call, a program that runs the turn. So what a
//! run had, took, was refused or waits for is read from one kind of event.

use serde::Serialize;
use swage_protocol::client::{
    permission::PermissionChoice,
    question::{AnswerScope, QuestionOwner},
    resource::{RefusedBecause, Resource, Standing},
};
use uuid::Uuid;

use crate::model::NewAuditEvent;

/// What was decided about something a run named or ran into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Had only because of how the run runs: recorded once for each thing in
    /// a turn.
    Had,
    /// Had by naming it, with nobody asked.
    Taken,
    /// The person has been asked. What they said is an event of its own, so
    /// one of these with none after it is a question left waiting.
    Asked,
    /// The person said yes, for as long as the scope says.
    Allowed(AnswerScope),
    /// The judge configured in the person's place answered.
    Judged {
        allowed: bool,
    },
    Refused(Option<RefusedBecause>),
}

/// Whose call a decision was made for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum DecidedFor {
    /// One of those a question can be put to the person for.
    Asker(QuestionOwner),
    /// The script a schedule's run starts with, which nobody attends and
    /// which has a session only where its schedule continues one.
    ScheduleRun { schedule_run_id: Uuid },
}

impl From<QuestionOwner> for DecidedFor {
    fn from(owner: QuestionOwner) -> Self {
        Self::Asker(owner)
    }
}

/// One decision, with the call it was made for.
#[derive(Debug, Clone)]
pub struct ResourceDecision<'a> {
    pub session_id: Option<Uuid>,
    pub owner: DecidedFor,
    pub tool: &'a str,
    pub call_id: Option<&'a str>,
    /// `None` where a command was stopped and what it says does not tell at
    /// what.
    pub resource: Option<&'a Resource>,
    pub standing: Standing,
    pub decision: &'a Decision,
    /// How the person chose for the run to run.
    pub permission: PermissionChoice,
    /// Whether the run is held to the limits of the run that handed it its
    /// work, where whoever records the decision knows.
    pub limits_handed_on: Option<bool>,
}

impl From<ResourceDecision<'_>> for NewAuditEvent {
    fn from(record: ResourceDecision<'_>) -> Self {
        let name = record.resource.map(Resource::to_string);
        let (decided, scope, because) = match record.decision {
            Decision::Had => ("had", None, None),
            Decision::Taken => ("taken", None, None),
            Decision::Asked => ("asked", None, None),
            Decision::Allowed(scope) => ("allowed", Some(scope), None),
            Decision::Judged { allowed: true } => ("allowed", None, None),
            Decision::Judged { allowed: false } => ("refused", None, None),
            Decision::Refused(because) => ("refused", None, *because),
        };
        let (entity_kind, entity_id) = match &record.owner {
            DecidedFor::Asker(QuestionOwner::Turn(id)) => ("turn", id),
            DecidedFor::Asker(QuestionOwner::ReplyAction(action)) => {
                ("reply_action", &action.invocation_id)
            }
            DecidedFor::Asker(QuestionOwner::Session(id)) => ("session", id),
            DecidedFor::ScheduleRun { schedule_run_id } => ("schedule_run", schedule_run_id),
        };
        Self {
            id: format!("resource-decided-{}", Uuid::new_v4()),
            session_id: record.session_id,
            entity_kind: entity_kind.into(),
            entity_id: entity_id.to_string(),
            event_kind: "resource_decided".into(),
            summary: format!(
                "{} {decided} for {}",
                name.as_deref().unwrap_or("something it did not name"),
                record.tool
            ),
            metadata: serde_json::json!({
                "resource": name,
                "standing": record.standing,
                "decision": decided,
                "scope": scope,
                "because": because,
                "judged": matches!(record.decision, Decision::Judged { .. }),
                "owner": record.owner,
                "preset": record.permission.preset,
                "ask_before_changes": record.permission.ask_before_changes,
                "limits_handed_on": record.limits_handed_on,
                "tool": record.tool,
                "call_id": record.call_id,
            }),
        }
    }
}
