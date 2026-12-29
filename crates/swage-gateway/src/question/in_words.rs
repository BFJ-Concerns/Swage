//! An answer the person gives by saying it: typed or spoken in the
//! conversation, or sent from a chat linked to it.
//!
//! An answer says yes or no and may say what the yes covers and whom it
//! is for ([`read`]). Anything else is a message to the agent. An answer
//! goes to the question open in that conversation ([`answer`]). Only the
//! ways a person's own message arrives come here, so no agent's words can
//! be an answer.
//!
//! "Yes" is also what a person says to the agent. Where the agent has asked
//! something itself, in the branch the person writes in, and waits for them
//! to answer it, a bare yes or no goes to the agent. The question is then
//! answered with the words it was put with: "allow" or "don't allow".
//!
//! An answer goes to the question the person had in front of them. One whose
//! time ran out as they answered is still that question, and so is one that
//! cannot be allowed for whom they said, so they are told so and no other
//! question takes the answer.

use chrono::{Duration, Utc};
use swage_core::GatewayError;
use swage_protocol::client::approval::{ApprovalDecision, ApprovalDecisionValue};
use swage_protocol::client::error::ErrorCode;
use swage_protocol::client::question::{AnswerScope, QuestionSubject};
use swage_protocol::client::resource::{Resource, ResourceItem};
use swage_storage::{ApprovalRequest, ApprovalState, MessageOrigin};
use uuid::Uuid;

use super::{chats, deadline};
use crate::state::AppState;

/// What a message that is an answer says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Said {
    allows: bool,
    /// Whom the yes is for, where the person said.
    scope: Option<AnswerScope>,
    /// Whether it could as well be said to the agent.
    bare: bool,
    about: About,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum About {
    AsAsked,
    Change,
    AnyAdministratorCommand,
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
    // A slash calls a skill, and other signs beside the words make them
    // something else than an answer: a question, a name, a quotation.
    let chars: Vec<char> = message.chars().collect();
    for (index, &character) in chars.iter().enumerate() {
        let apostrophe = matches!(character, '\'' | '’');
        if apostrophe {
            // An apostrophe belongs inside a contraction ("don't"), never at
            // the edge of a word or message ("'allow everywhere'").
            let inside_word = index > 0
                && chars[index - 1].is_alphanumeric()
                && chars
                    .get(index + 1)
                    .is_some_and(|next| next.is_alphanumeric());
            if !inside_word {
                return None;
            }
            continue;
        }
        let ordinary = character.is_alphanumeric()
            || character.is_whitespace()
            || matches!(
                character,
                '.' | ',' | ';' | ':' | '!' | '-' | '–' | '—' | '…'
            );
        if !ordinary {
            return None;
        }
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
            about: About::AsAsked,
        });
    }
    if is(KEEP) || is(PUT_BACK) {
        return Some(Said {
            allows: is(KEEP),
            scope: None,
            bare: false,
            about: About::Change,
        });
    }
    let allow = |yes: &str, scope: Option<AnswerScope>| {
        let about = match yes {
            "allow any administrator command"
            | "yes allow any administrator command"
            | "yes any administrator command"
            | "allow any admin command"
            | "yes allow any admin command"
            | "yes any admin command" => About::AnyAdministratorCommand,
            _ if BARE_YES.contains(&yes) || ALLOW.contains(&yes) => About::AsAsked,
            _ => return None,
        };
        Some(Said {
            allows: true,
            scope,
            bare: scope.is_none() && BARE_YES.contains(&yes),
            about,
        })
    };
    allow(&words, None).or_else(|| {
        FOR_WHOM.iter().find_map(|(scope, phrases)| {
            phrases.iter().find_map(|phrase| {
                let yes = words.strip_suffix(phrase)?.strip_suffix(' ')?;
                allow(yes, Some(*scope))
            })
        })
    })
}

/// The wider choice has to be on this question. Check it against the
/// subject too, so a different alternative can never take these words.
pub(super) fn wider_commands(question: &ApprovalRequest) -> Option<Vec<&Resource>> {
    let offered = question.alternatives.first()?;
    if question.offered.iter().all(AnswerScope::is_once)
        || question.subject.alternatives().first() != Some(offered)
    {
        return None;
    }
    let resources = match offered {
        QuestionSubject::Resource { resource } => std::slice::from_ref(resource),
        QuestionSubject::ScheduleNeeds { needs, .. } => needs.as_slice(),
        _ => return None,
    };
    let commands: Vec<_> = resources
        .iter()
        .filter(|resource| {
            matches!(
                &resource.item,
                ResourceItem::AdministratorCommand { call } if call.allows_any_command()
            )
        })
        .collect();
    (!commands.is_empty()).then_some(commands)
}

impl Said {
    /// Naming a question in a linked chat addresses the answer to Swage.
    pub(super) fn addressed(self) -> Self {
        Self {
            bare: false,
            ..self
        }
    }

    pub(super) fn allows(self) -> bool {
        self.allows
    }

    pub(super) fn scope(self) -> Option<AnswerScope> {
        self.scope
    }

    pub(super) fn is_bare(self) -> bool {
        self.bare
    }

    /// The answer this gives `question`, or `None` where it cannot be about
    /// that question. A scope the question does not offer leaves it open.
    /// A wider choice needs an explicit scope the question offers.
    pub(super) fn to(self, question: &ApprovalRequest) -> Option<Result<ApprovalDecision, String>> {
        if self.about == About::Change
            && !matches!(question.subject, QuestionSubject::KeepChange { .. })
        {
            return None;
        }
        // The switch is confirmed in the control the person makes it with. No
        // conversation or chat shows the question, so words said there, a no
        // included, are about something else.
        if question.subject == QuestionSubject::Unrestricted {
            return None;
        }
        // Allowing it would tell the agent that the person had done what it
        // asked of them, which saying so does not do.
        if self.allows && matches!(question.subject, QuestionSubject::SignIn { .. }) {
            return Some(Err(TO_BE_DONE_THERE.into()));
        }
        // Never look past the question on the page for one that happens
        // to offer a wider yes. In chat, keep it among the choices too.
        if self.about == About::AnyAdministratorCommand {
            if wider_commands(question).is_none() {
                return Some(Err(
                    "This question does not offer that choice. Nothing has changed.".into(),
                ));
            }
            if self.scope.is_none_or(|scope| scope.is_once()) {
                return Some(Err(format!(
                    "Nothing has changed. Say when the agent may run other administrator commands. {}",
                    chats::ways_to_allow(question)
                )));
            }
        }
        let scope = if self.allows {
            let offers = |scope: &AnswerScope| question.offered.contains(scope);
            match self.scope {
                None => *question.offered.first()?,
                Some(scope) if offers(&scope) => scope,
                Some(scope) => return Some(Err(not_offered(scope, question))),
            }
        } else {
            AnswerScope::Once
        };
        Some(Ok(ApprovalDecision {
            alternative: (self.about == About::AnyAdministratorCommand).then_some(0),
            decision: if self.allows {
                ApprovalDecisionValue::Approved
            } else {
                ApprovalDecisionValue::Rejected
            },
            scope,
            reason: None,
        }))
    }
}

/// What a person is told where the question before them cannot be allowed for
/// `said`.
fn not_offered(said: AnswerScope, question: &ApprovalRequest) -> String {
    format!(
        "This question cannot be allowed {}, so your answer changed nothing. {}",
        chats::said_for(said),
        chats::ways_to_allow(question)
    )
}

/// What a person is told where they say yes to a question that asks them to
/// do something themselves.
const TO_BE_DONE_THERE: &str = "This one is for you to do yourself, so nothing has changed yet. \
     Choose “Open the page” beside the question, in the conversation in Swage or on Activity, \
     or say “not now”.";

/// How an answer given in words was taken.
pub(crate) struct Answered {
    pub(crate) question: ApprovalRequest,
    pub(crate) allowed: bool,
    pub(crate) scope: AnswerScope,
    pub(super) alternative: Option<u32>,
    /// For a refused `KeepChange`, whether anything actually went back.
    pub(crate) keep_change_undone: Option<bool>,
}

/// An answer the person gave in words, and the open question that takes it.
pub(crate) struct Answer {
    pub(super) question: ApprovalRequest,
    /// What the person decided, or what they are told where the question
    /// takes no such answer.
    decision: Result<ApprovalDecision, String>,
}

/// How long after a question's time ran out words may still be meant for it.
pub(super) const JUST_NOW: Duration = Duration::seconds(10);

/// What a person is told of an answer that came too late, whatever closed
/// the question.
pub(crate) const TOO_LATE: &str =
    "That question is no longer open, so your answer changed nothing.";

impl Answer {
    pub(super) fn new(
        question: ApprovalRequest,
        decision: Result<ApprovalDecision, String>,
    ) -> Self {
        Self { question, decision }
    }

    /// Give the question its answer. An answer that changes nothing comes back
    /// as what the person is told of it: the question was answered on the page
    /// or ran out meanwhile, or takes no such answer. Nothing else is answered
    /// in its place.
    pub(crate) async fn give(
        self,
        state: &AppState,
    ) -> Result<Result<Answered, String>, GatewayError> {
        let Self { question, decision } = self;
        if question.state == ApprovalState::Expired {
            return Ok(Err(TOO_LATE.into()));
        }
        let decision = match decision {
            Ok(decision) => decision,
            Err(told) => return Ok(Err(told)),
        };
        let (allowed, scope, alternative) = (
            decision.decision == ApprovalDecisionValue::Approved,
            decision.scope,
            decision.alternative,
        );
        match crate::approval_scope::decide_approval_outcome(state, &question, decision, false)
            .await
        {
            Ok(keep_change_undone) => Ok(Ok(Answered {
                question,
                allowed,
                scope,
                alternative,
                keep_change_undone,
            })),
            Err(error) if error.code() == ErrorCode::Conflict => {
                tracing::debug!(approval_id = %question.id, %error, "a spoken answer found its question closed");
                Ok(Err(TOO_LATE.into()))
            }
            // The agent has no use for an answer that could not be taken, and
            // the person is told.
            Err(error) => Err(GatewayError::RuntimeError(error.to_string())),
        }
    }
}

/// Take the person's `message`, written in `thread_id` of `session_id` or in
/// its main thread, as the answer to the question open there. `None` where it
/// is no answer, or there is nothing for it to answer: it then goes to the
/// agent. An answer that changes nothing is refused, so that the person hears.
///
/// When `shown_approval_id` is `Some`, the page was showing that question when
/// the person sent the message: only that question can take the answer, and if
/// another window closed it meanwhile, the words never fall through to a
/// different question behind it.
pub(crate) async fn answer(
    state: &AppState,
    session_id: Uuid,
    thread_id: Option<Uuid>,
    message: &str,
    shown_approval_id: Option<Uuid>,
) -> Result<Option<Answered>, GatewayError> {
    let Some(said) = read(message) else {
        return Ok(None);
    };
    let open = open_in(state, session_id).await?;
    let front = if let Some(target_id) = shown_approval_id {
        if let Some(target) = open.into_iter().find(|question| question.id == target_id) {
            target
        } else {
            // The question the page was showing is already closed. If these
            // words could have answered it (and were not a bare reply to the
            // agent), tell the person it is no longer open rather than
            // answering whatever sits behind it.
            let Some(closed) = state.storage.get_approval(target_id).await? else {
                return Ok(None);
            };
            if said.to(&closed).is_none() {
                return Ok(None);
            }
            if said.bare
                && let Some(thread) = waiting_agent(state, session_id, thread_id).await?
                && !waits_in(state, &closed, thread).await?
            {
                return Ok(None);
            }
            return Err(GatewayError::RuntimeError(TOO_LATE.into()));
        }
    } else {
        // The page puts one question in front of the person at a time. Never
        // skip past the front question to answer a different one behind it
        // (for instance, "keep it" when a permission question is on show).
        let visible: Vec<_> = open
            .into_iter()
            .filter(|question| question.subject != QuestionSubject::Unrestricted)
            .collect();
        if visible.is_empty() {
            return Ok(None);
        }
        if said.bare
            && let Some(thread) = waiting_agent(state, session_id, thread_id).await?
        {
            let mut found = None;
            for question in visible {
                if waits_in(state, &question, thread).await? {
                    found = Some(question);
                    break;
                }
            }
            let Some(front) = found else {
                return Ok(None);
            };
            front
        } else {
            visible.into_iter().next().expect("non-empty")
        }
    };
    if shown_approval_id.is_some()
        && said.bare
        && let Some(thread) = waiting_agent(state, session_id, thread_id).await?
        && !waits_in(state, &front, thread).await?
    {
        return Ok(None);
    }
    let Some(decision) = said.to(&front) else {
        return Ok(None);
    };
    Answer::new(front, decision)
        .give(state)
        .await?
        .map(Some)
        .map_err(GatewayError::RuntimeError)
}

/// The questions the person can have before them in `session_id`, the first
/// asked first.
async fn open_in(state: &AppState, session_id: Uuid) -> Result<Vec<ApprovalRequest>, GatewayError> {
    let asked = state.storage.list_session_approvals(session_id).await?;
    before_the_person(state, asked).await
}

/// Those of `asked` that are open, and those whose time ran out just now, the
/// first asked first.
pub(super) async fn before_the_person(
    state: &AppState,
    asked: Vec<ApprovalRequest>,
) -> Result<Vec<ApprovalRequest>, GatewayError> {
    let (pending, settled): (Vec<_>, Vec<_>) = asked
        .into_iter()
        .partition(|question| question.state == ApprovalState::Pending);
    let mut before_them: Vec<_> = settled
        .into_iter()
        .filter(|question| question.state == ApprovalState::Expired && ran_out_just_now(question))
        .collect();
    let mut open = deadline::pending_questions(state, pending.clone())
        .await
        .map_err(|error| GatewayError::RuntimeError(error.to_string()))?;
    before_them.extend(
        pending
            .into_iter()
            .filter(ran_out_just_now)
            .filter(|question| !open.iter().any(|open| open.id == question.id))
            .map(|question| ApprovalRequest {
                state: ApprovalState::Expired,
                ..question
            }),
    );
    before_them.append(&mut open);
    // One a turn waits on holds work up; it was also the last to be put.
    before_them.sort_by_key(|question| (question.owner.turn_id().is_none(), question.created_at));
    Ok(before_them)
}

fn ran_out_just_now(question: &ApprovalRequest) -> bool {
    let now = Utc::now();
    question
        .timeout_at
        .is_some_and(|at| at <= now && at > now - JUST_NOW)
}

/// Whether the turn that waits on `question` is one of `thread_id`.
pub(super) async fn waits_in(
    state: &AppState,
    question: &ApprovalRequest,
    thread_id: Uuid,
) -> Result<bool, GatewayError> {
    let Some(turn_id) = question.owner.turn_id() else {
        return Ok(false);
    };
    let turn = state.storage.get_turn(turn_id).await?;
    Ok(turn.is_some_and(|turn| turn.thread_id == thread_id))
}

/// The thread the person writes in, `thread_id` or the main one, where its
/// agent waits for them: its latest reply there asks something, and they have
/// written nothing since. A bare "yes" there is the agent's.
pub(super) async fn waiting_agent(
    state: &AppState,
    session_id: Uuid,
    thread_id: Option<Uuid>,
) -> Result<Option<Uuid>, GatewayError> {
    let storage = state.storage.as_ref();
    let thread =
        crate::thread_selection::resolve_thread_for_session(storage, session_id, thread_id).await?;
    let written = storage.list_queued_turn_inputs(session_id).await?;
    if written
        .iter()
        .any(|input| input.thread_id == thread.id && input.origin == MessageOrigin::User)
    {
        return Ok(None);
    }
    let messages = storage.list_messages_by_thread(thread.id).await?;
    let latest = messages
        .iter()
        .rev()
        .filter(|message| !message.content.trim().is_empty())
        .find(|message| {
            matches!(
                message.origin,
                MessageOrigin::User | MessageOrigin::Assistant
            )
        });
    let asks = latest.is_some_and(|latest| {
        latest.origin == MessageOrigin::Assistant && asks_something(&latest.content)
    });
    Ok(asks.then_some(thread.id))
}

/// Whether `character` is a question mark in Latin or another script.
fn is_question_mark(character: char) -> bool {
    matches!(
        character,
        '?' | '？' | '؟' | '¿' | ';' | '՞' | '፧' | '⸮' | '‽' | '꘏' | '𑅃'
    )
}

/// Whether a sentence of `reply` is a question, wherever in it that stands.
/// Code and lines quoted from elsewhere ask the person nothing.
fn asks_something(reply: &str) -> bool {
    let mut code = false;
    reply.lines().map(str::trim_start).any(|line| {
        if line.starts_with("```") || line.starts_with("~~~") {
            code = !code;
            return false;
        }
        !code
            && !line.starts_with('>')
            && line.split_whitespace().any(|word| {
                let trimmed = word.trim_end_matches([
                    '*', '_', ')', ']', '"', '”', '\'', '’', '」', '』', '）', '》',
                ]);
                trimmed.chars().last().is_some_and(is_question_mark)
                    || word
                        .trim_start_matches(['*', '_', '(', '[', '"', '“', '\'', '‘'])
                        .starts_with('¿')
            })
    })
}

#[cfg(test)]
mod tests;
