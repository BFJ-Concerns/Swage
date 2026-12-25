//! An answer the person gives by saying it: typed or spoken in the
//! conversation, or sent from a chat linked to it.
//!
//! A message is an answer only where the whole of it says yes or no, with
//! nothing but whom the yes is for beside it ([`read`]); anything else is a
//! message to the agent, as it always was. What it answers is the question
//! open in that conversation ([`answer`]). Only the ways a person's own
//! message arrives come here, so no agent's words can be an answer.
//!
//! "Yes" is also what a person says to the agent. Where the agent has asked
//! something itself since the question was put, a bare yes or no goes to the
//! agent, and the question is answered with the words it was put with:
//! "allow" or "don't allow".

use chrono::{DateTime, Utc};
use swage_core::GatewayError;
use swage_protocol::client::approval::{ApprovalDecision, ApprovalDecisionValue};
use swage_protocol::client::error::ErrorCode;
use swage_protocol::client::question::{AnswerScope, QuestionOwner, QuestionSubject};
use swage_storage::ApprovalRequest;
use uuid::Uuid;

use super::deadline;
use crate::state::AppState;

/// What a message that is an answer says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Said {
    allows: bool,
    /// Whom the yes is for, where the person said.
    scope: Option<AnswerScope>,
    /// Whether it could as well be said to the agent.
    pub(super) bare: bool,
    /// Whether it speaks of a change that was made, and so answers only a
    /// question whether to keep one.
    of_a_change: bool,
}

const BARE_YES: &[&str] = &[
    "yes",
    "y",
    "yeah",
    "yep",
    "yes please",
    "ok",
    "okay",
    "sure",
    "go ahead",
    "yes go ahead",
    "do it",
    "yes do it",
];
const ALLOW: &[&str] = &[
    "allow",
    "allow it",
    "allow that",
    "allow this",
    "yes allow it",
    "yes allow",
    "approve",
    "approve it",
    "approved",
    "allowed",
];
const BARE_NO: &[&str] = &[
    "no",
    "n",
    "nope",
    "no thanks",
    "no thank you",
    "dont",
    "do not",
    "not now",
    "no dont",
];
const REFUSE: &[&str] = &[
    "dont allow",
    "dont allow it",
    "dont allow that",
    "do not allow",
    "do not allow it",
    "no dont allow it",
    "deny",
    "deny it",
    "refuse",
    "refuse it",
    "reject",
    "reject it",
];
const KEEP: &[&str] = &[
    "keep it",
    "keep that",
    "keep this",
    "yes keep it",
    "keep the change",
];
const PUT_BACK: &[&str] = &[
    "put it back",
    "change it back",
    "undo it",
    "undo that",
    "dont keep it",
    "no put it back",
    "no change it back",
];
/// Whom a yes is for, by what the person may say after it.
const FOR_WHOM: &[(AnswerScope, &[&str])] = &[
    (
        AnswerScope::Once,
        &[
            "once",
            "just once",
            "this once",
            "just this once",
            "this time",
            "just this time",
            "for this run",
            "this run",
        ],
    ),
    (
        AnswerScope::Session,
        &[
            "for this conversation",
            "for this chat",
            "for this session",
            "in this conversation",
            "in this chat",
        ],
    ),
    (AnswerScope::Topic, &["for this topic", "in this topic"]),
    (
        AnswerScope::Schedule,
        &["for this schedule", "for the schedule", "for every run"],
    ),
    (AnswerScope::Task, &["for this task", "for the task"]),
    (AnswerScope::Agent, &["for this agent", "for the agent"]),
    (
        AnswerScope::Everywhere,
        &[
            "everywhere",
            "always",
            "for everyone",
            "for every agent",
            "for everything",
        ],
    ),
];

/// Read `message` as an answer, or `None` where it is a message like any
/// other.
pub(crate) fn read(message: &str) -> Option<Said> {
    // The longest answer there is to give is far shorter than this.
    if message.len() > 80 {
        return None;
    }
    let words = message
        .to_lowercase()
        .replace(['\'', '’'], "")
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let is = |known: &[&str]| known.contains(&words.as_str());
    if is(BARE_NO) || is(REFUSE) {
        return Some(Said {
            allows: false,
            scope: None,
            bare: is(BARE_NO),
            of_a_change: false,
        });
    }
    if is(BARE_YES) || is(ALLOW) {
        return Some(Said {
            allows: true,
            scope: None,
            bare: is(BARE_YES),
            of_a_change: false,
        });
    }
    if is(KEEP) || is(PUT_BACK) {
        return Some(Said {
            allows: is(KEEP),
            scope: None,
            bare: false,
            of_a_change: true,
        });
    }
    FOR_WHOM.iter().find_map(|(scope, phrases)| {
        phrases.iter().find_map(|phrase| {
            let yes = words.strip_suffix(phrase)?.trim_end();
            (BARE_YES.contains(&yes) || ALLOW.contains(&yes)).then_some(Said {
                allows: true,
                scope: Some(*scope),
                bare: false,
                of_a_change: false,
            })
        })
    })
}

impl Said {
    /// The answer this gives `question`, or `None` where the question takes
    /// no such answer. One said for more than the question offers is given
    /// for the one time, which is never more than was said.
    fn to(self, question: &ApprovalRequest) -> Option<ApprovalDecision> {
        if self.of_a_change && !matches!(question.subject, QuestionSubject::KeepChange { .. }) {
            return None;
        }
        // The switch is confirmed in the control the person makes it with. No
        // conversation or chat shows the question, so words said there, a no
        // included, are about something else.
        if question.subject == QuestionSubject::Unrestricted {
            return None;
        }
        let scope = if self.allows {
            if !question.subject.allowed_by_word() {
                return None;
            }
            let offers = |scope: &AnswerScope| question.offered.contains(scope);
            match self.scope {
                None => *question.offered.first()?,
                Some(scope) if offers(&scope) => scope,
                Some(_) => Some(AnswerScope::Once).filter(offers)?,
            }
        } else {
            AnswerScope::Once
        };
        Some(ApprovalDecision {
            decision: if self.allows {
                ApprovalDecisionValue::Approved
            } else {
                ApprovalDecisionValue::Rejected
            },
            scope,
            reason: None,
        })
    }
}

/// How an answer given in words was taken.
pub(crate) struct Answered {
    pub(crate) question: ApprovalRequest,
    pub(crate) allowed: bool,
    pub(crate) scope: AnswerScope,
}

/// An answer the person gave in words, and the open question that takes it.
pub(crate) struct Answer {
    pub(super) question: ApprovalRequest,
    decision: ApprovalDecision,
}

impl Answer {
    /// Give the question its answer. `None` where it was answered on the page
    /// or ran out meanwhile: nothing else is answered in its place.
    pub(crate) async fn give(self, state: &AppState) -> Result<Option<Answered>, GatewayError> {
        let Self { question, decision } = self;
        let (allowed, scope) = (
            decision.decision == ApprovalDecisionValue::Approved,
            decision.scope,
        );
        match crate::approval_scope::decide_approval(state, &question, decision).await {
            Ok(()) => Ok(Some(Answered {
                question,
                allowed,
                scope,
            })),
            Err(error) if error.code() == ErrorCode::Conflict => {
                tracing::debug!(approval_id = %question.id, %error, "a spoken answer found its question closed");
                Ok(None)
            }
            // The agent has no use for an answer that could not be taken, and
            // the person is told.
            Err(error) => Err(GatewayError::RuntimeError(error.to_string())),
        }
    }
}

/// Take the person's `message` in `session_id` as the answer to the question
/// open there. `None` where it is no answer, or there is nothing for it to
/// answer: it then goes to the agent.
pub(crate) async fn answer(
    state: &AppState,
    session_id: Uuid,
    message: &str,
) -> Result<Option<Answered>, GatewayError> {
    let Some(said) = read(message) else {
        return Ok(None);
    };
    let open = open_in(state, session_id).await?;
    match answer_to(state, said, open).await? {
        Some(answer) => answer.give(state).await,
        None => Ok(None),
    }
}

/// The questions open in `session_id`, the first asked first.
pub(crate) async fn open_in(
    state: &AppState,
    session_id: Uuid,
) -> Result<Vec<ApprovalRequest>, GatewayError> {
    let mut open = deadline::pending_questions(
        state,
        state.storage.list_pending_by_session(session_id).await?,
    )
    .await
    .map_err(|error| GatewayError::RuntimeError(error.to_string()))?;
    // One a turn waits on holds work up; it was also the last to be put.
    open.sort_by_key(|question| (question.owner.turn_id().is_none(), question.created_at));
    Ok(open)
}

/// What was `said` as the answer to the first of `open` that takes it.
pub(crate) async fn answer_to(
    state: &AppState,
    said: Said,
    open: Vec<ApprovalRequest>,
) -> Result<Option<Answer>, GatewayError> {
    for question in open {
        if said.bare
            && let QuestionOwner::Session(session_id) = question.owner
        {
            let thread = super::waiting::thread_of(state, session_id, &question).await?;
            let agent_asked = when_the_agent_asked(state, thread.id).await?;
            if agent_asked.is_some_and(|at| at > question.created_at) {
                continue;
            }
        }
        if let Some(decision) = said.to(&question) {
            return Ok(Some(Answer { question, decision }));
        }
    }
    Ok(None)
}

/// When the agent asked something of its own in `thread_id`, where its latest
/// reply there ends by doing so. A bare "yes" to a question put before then
/// is the agent's.
pub(super) async fn when_the_agent_asked(
    state: &AppState,
    thread_id: Uuid,
) -> Result<Option<DateTime<Utc>>, GatewayError> {
    let messages = state.storage.list_messages_by_thread(thread_id).await?;
    let latest = messages.iter().rev().find(|message| {
        message.role == swage_core::Role::Assistant && !message.content.trim().is_empty()
    });
    Ok(latest
        .filter(|reply| {
            reply
                .content
                .trim_end()
                .trim_end_matches(['*', '_', ')', '"', '”'])
                .ends_with('?')
        })
        .map(|reply| reply.created_at))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_that_only_says_yes_or_no_is_an_answer() {
        for (message, allows, scope, bare) in [
            ("Keep it.", true, None, false),
            ("Put it back!", false, None, false),
            ("Yes.", true, None, true),
            ("OK!", true, None, true),
            ("allow it", true, None, false),
            ("Yes, always", true, Some(AnswerScope::Everywhere), false),
            (
                "yes, for this schedule.",
                true,
                Some(AnswerScope::Schedule),
                false,
            ),
            ("Allow just this once", true, Some(AnswerScope::Once), false),
            ("Yes for this agent", true, Some(AnswerScope::Agent), false),
            ("no", false, None, true),
            ("Don’t allow it", false, None, false),
            ("Do not allow", false, None, false),
        ] {
            let of_a_change = message.contains(" it") && !message.contains("llow");
            let said = Said {
                allows,
                scope,
                bare,
                of_a_change,
            };
            assert_eq!(read(message), Some(said), "{message}");
        }
    }

    #[test]
    fn a_message_that_says_anything_more_is_the_agents() {
        for message in [
            "yes, and rename the file too",
            "no, use the other folder",
            "always",
            "allow me to explain",
            "ok so what about the invoice",
            "",
        ] {
            assert_eq!(read(message), None, "{message}");
        }
    }
}
