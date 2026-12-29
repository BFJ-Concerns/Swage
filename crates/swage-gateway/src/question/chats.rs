//! Questions put, and answered, in the chats linked to Swage.
//!
//! A linked chat is somewhere the person is reached, so a question goes to
//! it as well as to the page: to the chats that talk to the conversation
//! asking or, where the work is nobody's conversation, as a schedule's run
//! is, to every one of them. Which chats a question went to is worked out
//! again from that rule as an answer arrives, so it needs no record of its
//! own and an answer finds its question after a restart.

use swage_core::GatewayError;
use swage_protocol::client::question::{AnswerScope, QuestionOwner, QuestionSubject};
use swage_protocol::client::resource::ResourceItem;
use swage_storage::{ApprovalRequest, ApprovalState};
use uuid::Uuid;

use super::in_words::{self, Answer, Answered};
use crate::channel_gateway::{
    ChannelOrigin, DeliveryAttribution, DeliveryTarget, deliver_to_targets, origin_of_link,
};
use crate::state::AppState;

/// The chats `question` is put in.
pub(crate) async fn chats_for(
    state: &AppState,
    question: &ApprovalRequest,
) -> Result<Vec<ChannelOrigin>, GatewayError> {
    let links = state.storage.list_channel_links().await?;
    if links.is_empty() {
        return Ok(Vec::new());
    }
    let conversation = match (question.owner, question.session_id) {
        (QuestionOwner::Session(id), _) => id,
        (_, Some(id)) => crate::resumption::conversation_of(state, id).await?,
        (_, None) => return Ok(Vec::new()),
    };
    let somebodys = state
        .storage
        .get_session(conversation)
        .await?
        .is_some_and(|session| crate::turn::is_person_conversation(&session.origin));
    links
        .into_iter()
        .filter(|link| !somebodys || link.session_id == Some(conversation))
        .map(|link| origin_of_link(&link))
        .collect()
}

/// [`tell`], apart from the work that asks: a chat that is slow to take the
/// question holds nothing up there.
pub(crate) fn tell_of(state: &AppState, question: Uuid) {
    let state = state.clone();
    tokio::spawn(async move {
        if let Ok(Some(question)) = state.storage.get_approval(question).await {
            tell(&state, &question).await;
        }
    });
}

/// Put `question` in the chats it goes to. A chat that cannot be reached
/// takes nothing from the question, which is on the page as well.
pub(crate) async fn tell(state: &AppState, question: &ApprovalRequest) {
    let targets: Vec<DeliveryTarget> = match chats_for(state, question).await {
        Ok(chats) => chats.iter().map(ChannelOrigin::home_target).collect(),
        Err(error) => {
            tracing::warn!(approval_id = %question.id, %error, "cannot find the chats a question goes to");
            return;
        }
    };
    let (Some(session_id), false) = (question.session_id, targets.is_empty()) else {
        return;
    };
    // Work that has stopped meanwhile took its question with it.
    if !matches!(
        state.storage.get_approval(question.id).await,
        Ok(Some(now)) if now.state == ApprovalState::Pending
    ) {
        return;
    }
    let attribution = DeliveryAttribution {
        turn_id: question.owner.turn_id(),
        ..Default::default()
    };
    if let Err(error) =
        deliver_to_targets(state, session_id, attribution, &targets, &as_text(question)).await
    {
        tracing::warn!(approval_id = %question.id, %error, "a question could not be sent to a linked chat");
    }
}

/// Whether a linked chat talks to `session_id`.
pub(crate) async fn talks_to(state: &AppState, session_id: Uuid) -> Result<bool, GatewayError> {
    Ok(state
        .storage
        .list_channel_links()
        .await?
        .iter()
        .any(|link| link.session_id == Some(session_id)))
}

/// Say `content` in the chats that talk to `session_id`.
pub(crate) async fn say(state: &AppState, session_id: Uuid, content: &str) {
    let said = async {
        let targets = state
            .storage
            .list_channel_links()
            .await?
            .iter()
            .filter(|link| link.session_id == Some(session_id))
            .map(|link| origin_of_link(link).map(|chat| chat.home_target()))
            .collect::<Result<Vec<_>, _>>()?;
        if !targets.is_empty() {
            deliver_to_targets(
                state,
                session_id,
                DeliveryAttribution::default(),
                &targets,
                content,
            )
            .await?;
        }
        Ok::<_, GatewayError>(())
    };
    if let Err(error) = said.await {
        tracing::warn!(%session_id, %error, "a notice could not be sent to a linked chat");
    }
}

/// The short answers, with a code when the person needs to choose.
fn replies(question: &ApprovalRequest, suffix: &str) -> String {
    if !question.subject.allowed_by_word() {
        format!("Answer this one in Swage, or reply “not now{suffix}”.")
    } else if matches!(question.subject, QuestionSubject::KeepChange { .. }) {
        format!("Reply “keep it{suffix}” or “put it back{suffix}”.")
    } else {
        format!("Reply “allow{suffix}” or “don’t allow{suffix}”.")
    }
}

/// The question as a chat shows it, with the words that answer it.
fn as_text(question: &ApprovalRequest) -> String {
    let mut text = format!(
        "#{} {}\n\n{}",
        code(question),
        question.prompt,
        replies(question, "")
    );
    if question.offered.len() > 1 || !question.alternatives.is_empty() {
        text.push_str(&format!(" {}", ways_to_allow(question)));
        if let Some(more) = allowed_for_longer(&question.subject) {
            text.push_str(&format!(
                " Unless it is just this once, a yes also allows {more}."
            ));
        }
    }
    text
}

/// How far each yes in words reaches, where a question offers these.
pub(super) fn ways_to_allow(question: &ApprovalRequest) -> String {
    let [plain, others @ ..] = question.offered.as_slice() else {
        return String::new();
    };
    let mut how = format!("“Allow” is {}.", lasts(*plain, &question.subject));
    if !others.is_empty() {
        let others: Vec<_> = others
            .iter()
            .map(|scope| format!("“allow {}”", said_for(*scope)))
            .collect();
        how.push_str(&format!(" You can also say {}.", others.join(", ")));
    }
    if let Some(wider) = wider_reply(question, "") {
        how.push_str(&format!(
            " These replies cover the exact actions shown. {wider}"
        ));
    }
    how
}

/// A schedule can offer a single scope and still offer both choices.
fn wider_reply(question: &ApprovalRequest, suffix: &str) -> Option<String> {
    in_words::wider_commands(question)?;
    let mut scopes = question
        .offered
        .iter()
        .filter(|scope| !scope.is_once())
        .map(|scope| said_for(*scope));
    let example = scopes.next()?;
    let mut how = format!(
        "For other commands, say “allow any administrator command {example}{suffix}”. \
         Only the computer and login shown for each command are covered."
    );
    let others: Vec<_> = scopes.map(|scope| format!("“{scope}”")).collect();
    if !others.is_empty() {
        how.push_str(&format!(
            " You can replace “{example}” with {}.",
            others.join(", ")
        ));
    }
    Some(how)
}

/// What a yes for longer than once allows that the question, which shows one
/// call, does not.
fn allowed_for_longer(subject: &QuestionSubject) -> Option<String> {
    match subject {
        QuestionSubject::ToolCall { tool, action: None } => Some(format!(
            "every later call of `{tool}` there, whatever it does"
        )),
        QuestionSubject::ToolCall {
            tool,
            action: Some(action),
        } => Some(format!("every later `{action}` by `{tool}` there")),
        QuestionSubject::Skill { .. }
        | QuestionSubject::Location { .. }
        | QuestionSubject::Site { .. }
        | QuestionSubject::Secret { .. }
        | QuestionSubject::Resource { .. }
        | QuestionSubject::ScheduleNeeds { .. }
        | QuestionSubject::SignIn { .. }
        | QuestionSubject::Unsandboxed
        | QuestionSubject::Unrestricted
        | QuestionSubject::KeepChange { .. } => None,
    }
}

/// What the person says after "allow" to give a yes this far.
pub(super) fn said_for(scope: AnswerScope) -> &'static str {
    match scope {
        AnswerScope::Once => "just this once",
        AnswerScope::Session => "for this conversation",
        AnswerScope::Topic => "for this topic",
        AnswerScope::Schedule => "for this schedule",
        AnswerScope::Task => "for this task",
        AnswerScope::Agent => "for this agent",
        AnswerScope::Everywhere => "everywhere",
    }
}

/// How far a yes to `subject` reaches, told to the person. For this once can
/// be more than one act: a login is given to the whole command, and a place
/// is open for as long as the agent works in it.
fn lasts(scope: AnswerScope, subject: &QuestionSubject) -> &'static str {
    let once = scope.is_once().then(|| subject.resource()).flatten();
    match once.map(|resource| resource.item) {
        Some(ResourceItem::Login { .. }) => "for this command",
        Some(
            ResourceItem::Folder { .. }
            | ResourceItem::Site { .. }
            | ResourceItem::LocalService { .. },
        ) => "until the agent has finished this turn",
        _ => reaches(scope),
    }
}

/// How far a yes reaches.
pub(crate) fn reaches(scope: AnswerScope) -> &'static str {
    match scope {
        AnswerScope::Once => "for this one time",
        AnswerScope::Session => "for this conversation",
        AnswerScope::Topic => "for this topic, from now on",
        AnswerScope::Schedule => "for this schedule, from now on",
        AnswerScope::Task => "for this task, from now on",
        AnswerScope::Agent => "for this agent, from now on",
        AnswerScope::Everywhere => "everywhere, from now on",
    }
}

/// A reply is consumed from the inbox before any decision is made, including
/// when all we do is ask which question the person meant.
pub(crate) enum Reply {
    Answer(Box<Answer>),
    Notice(String),
}

impl Reply {
    pub(crate) async fn give(self, state: &AppState) -> Result<String, GatewayError> {
        match self {
            Self::Notice(text) => Ok(text),
            Self::Answer(answer) => match answer.give(state).await? {
                Ok(answered) => Ok(taken(&answered)),
                Err(told) => Ok(told),
            },
        }
    }
}

/// Use part of the stored id so codes survive restarts and changes to the
/// list. Where two share a code, show their whole ids instead.
fn code(question: &ApprovalRequest) -> String {
    format!("{:08x}", question.id.as_fields().0)
}

fn which(choices: &[Answer], full: bool) -> Reply {
    let mut text = String::from(
        "Which question do you mean? Nothing has changed. Put the code after your answer.",
    );
    for choice in choices {
        let question = &choice.question;
        let reference = if full {
            question.id.simple().to_string()
        } else {
            code(question)
        };
        let how = if question.state == ApprovalState::Expired {
            "This question has just closed.".to_owned()
        } else {
            let suffix = format!(" #{reference}");
            let mut how = replies(question, &suffix);
            if let Some(wider) = wider_reply(question, &suffix) {
                how.push_str(&format!(" {wider}"));
            }
            how
        };
        text.push_str(&format!("\n\n#{reference} {}\n{how}", question.prompt));
    }
    Reply::Notice(text)
}

/// Only a code at the end of an otherwise complete answer names a question.
/// A code that has gone away never becomes an answer to the one left.
pub(crate) async fn answer(
    state: &AppState,
    chat: &ChannelOrigin,
    session_id: Uuid,
    message: &str,
) -> Result<Option<Reply>, GatewayError> {
    let message = message.trim();
    let (words, reference) = message
        .rsplit_once(char::is_whitespace)
        .and_then(|(words, last)| Some((words, last.strip_prefix('#')?)))
        .filter(|(_, code)| {
            matches!(code.len(), 8 | 32) && code.bytes().all(|c| c.is_ascii_hexdigit())
        })
        .map_or((message, None), |(words, code)| (words, Some(code)));
    let Some(said) = in_words::read(words) else {
        return Ok(None);
    };

    // Use the same destinations as tell, from one view of both the
    // conversation's own questions and any others sent to this chat.
    let mut asked = Vec::new();
    let mut matches = 0;
    for question in state.storage.list_approvals().await? {
        if let Some(reference) = reference {
            let id = question.id.simple().to_string();
            if !id[..reference.len()].eq_ignore_ascii_case(reference) {
                continue;
            }
            // Count even a closed question with the same short code. A
            // late answer for it must never settle the one still waiting.
            matches += 1;
        }
        if (question.state == ApprovalState::Pending
            || (question.state == ApprovalState::Expired && in_words::ran_out_just_now(&question)))
            && chats_for(state, &question).await?.contains(chat)
        {
            asked.push(question);
        }
    }
    let open = in_words::before_the_person(state, asked).await?;
    let said = if reference.is_some() {
        said.addressed()
    } else {
        said
    };
    let mut choices = in_words::answers_to(state, said, session_id, None, open).await?;
    Ok(match choices.len() {
        0 if reference.is_some() => Some(Reply::Notice(in_words::TOO_LATE.into())),
        0 => None,
        1 if matches <= 1 => choices.pop().map(|answer| Reply::Answer(Box::new(answer))),
        _ => Some(which(&choices, matches > 1)),
    })
}

/// Say in the chat how its answer was taken.
fn taken(answered: &Answered) -> String {
    if matches!(
        answered.question.subject,
        QuestionSubject::KeepChange { .. }
    ) {
        return if answered.allowed {
            "Kept.".to_owned()
        } else {
            "It goes back to how it was.".to_owned()
        };
    }
    let what = if answered.allowed {
        let lasts = lasts(answered.scope, &answered.question.subject);
        let mut what = format!("Allowed, {lasts}.");
        if answered.alternative == Some(0)
            && let Some(commands) = in_words::wider_commands(&answered.question)
        {
            for command in commands {
                what.push_str(&format!(
                    "\nThe agent may {}.",
                    super::wording::resource_words(command)
                ));
            }
        }
        what
    } else {
        "Not allowed. Nothing was done.".to_owned()
    };
    format!("{what}\n\n{}", answered.question.prompt)
}

#[cfg(test)]
mod tests;
