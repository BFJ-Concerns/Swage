//! Questions put, and answered, in the chats linked to Swage.
//!
//! A linked chat is somewhere the person is reached, so a question goes to
//! it as well as to the page: to the chats that talk to the conversation
//! asking or, where the work is nobody's conversation, as a schedule's run
//! is, to every one of them. Each delivery is recorded with its timestamp so
//! that only a chat that actually received a question, and only a reply sent
//! after that delivery, can answer it.

use chrono::{DateTime, Utc};
use swage_core::GatewayError;
use swage_protocol::client::question::{AnswerScope, QuestionOwner, QuestionSubject};
use swage_protocol::client::resource::ResourceItem;
use swage_storage::{ApprovalRequest, ApprovalState};
use uuid::Uuid;

use super::deadline;
use super::in_words::{self, Answer, Answered, Said};
use crate::channel_gateway::{
    ChannelOrigin, DeliveryAttribution, deliver_to_targets, origin_of_link,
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
/// takes nothing from the question, which is on the page as well. Checks
/// before each chat that the question is still pending so settled work stops
/// being offered to further chats.
pub(crate) async fn tell(state: &AppState, question: &ApprovalRequest) {
    let chats = match chats_for(state, question).await {
        Ok(chats) => chats,
        Err(error) => {
            tracing::warn!(approval_id = %question.id, %error, "cannot find the chats a question goes to");
            return;
        }
    };
    let (Some(session_id), false) = (question.session_id, chats.is_empty()) else {
        return;
    };
    let text = text_of(state, question).await;
    let attribution = DeliveryAttribution {
        turn_id: question.owner.turn_id(),
        ..Default::default()
    };
    for chat in chats {
        // Work that has stopped or been answered meanwhile takes its question
        // with it; do not offer it to further chats.
        if !matches!(
            state.storage.get_approval(question.id).await,
            Ok(Some(now)) if now.state == ApprovalState::Pending
        ) {
            return;
        }
        let sent_at = Utc::now();
        if let Err(error) =
            deliver_to_targets(state, session_id, attribution, &[chat.home_target()], &text).await
        {
            tracing::warn!(approval_id = %question.id, %error, "a question could not be sent to a linked chat");
            continue;
        }
        if let Err(error) = state
            .storage
            .record_chat_delivery(
                question.id,
                chat.integration.as_metadata_value(),
                &chat.account,
                &chat.conversation,
                sent_at,
            )
            .await
        {
            tracing::warn!(approval_id = %question.id, %error, "could not record chat delivery of question");
        }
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

/// The question as a chat shows it, with its stored short speakable code.
async fn text_of(state: &AppState, question: &ApprovalRequest) -> String {
    let label = code_of(state, question).await;
    as_text_with_code(question, &label)
}

/// The question as a chat shows it, with the words that answer it.
fn as_text_with_code(question: &ApprovalRequest, label: &str) -> String {
    let mut text = format!("#{label} {}\n\n{}", question.prompt, replies(question, ""));
    let needs_length = question.offered.len() > 1
        || question
            .offered
            .first()
            .is_some_and(|scope| !scope.is_once());
    if needs_length {
        text.push_str(&format!(" {}", ways_to_allow(question)));
        if question.offered.len() > 1
            && let Some(more) = allowed_for_longer(&question.subject)
        {
            text.push_str(&format!(
                " Unless it is just this once, a yes also allows {more}."
            ));
        }
    }
    text
}

/// How far each yes in words reaches, where a question offers these.
pub(super) fn ways_to_allow(question: &ApprovalRequest) -> String {
    ways_with_code(question, "")
}

fn ways_with_code(question: &ApprovalRequest, suffix: &str) -> String {
    let [plain, others @ ..] = question.offered.as_slice() else {
        return String::new();
    };
    let mut how = format!(
        "“Allow” is {}.",
        lasts(*plain, &question.subject, question.owner)
    );
    if !others.is_empty() {
        let others: Vec<_> = others
            .iter()
            .map(|scope| format!("“allow {}”", said_for(*scope)))
            .collect();
        how.push_str(&format!(" You can also say {}.", others.join(", ")));
    }
    if let Some(wider) = wider_reply(question, suffix) {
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
        QuestionSubject::ToolVersion { .. }
        | QuestionSubject::Skill { .. }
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
/// is open for as long as the agent works in it (or for the duration of a
/// plugin button's action).
fn lasts(scope: AnswerScope, subject: &QuestionSubject, owner: QuestionOwner) -> &'static str {
    let once = scope.is_once().then(|| subject.resource()).flatten();
    match once.map(|resource| resource.item) {
        Some(ResourceItem::Login { .. }) => "for this command",
        Some(
            ResourceItem::Folder { .. }
            | ResourceItem::Site { .. }
            | ResourceItem::LocalService { .. },
        ) => {
            if matches!(owner, QuestionOwner::ReplyAction(_)) {
                "for this action"
            } else {
                "until the agent has finished this turn"
            }
        }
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

/// Short speakable code from storage (`1`, `2`, `3`, ...), falling back to a
/// hex prefix of the question id where no numeric code is stored.
async fn code_of(state: &AppState, question: &ApprovalRequest) -> String {
    match state.storage.chat_code_of(question.id).await {
        Ok(Some(number)) => number.to_string(),
        _ => hex_code(question),
    }
}

fn hex_code(question: &ApprovalRequest) -> String {
    format!("{:08x}", question.id.as_fields().0)
}

/// Reference a person writes or speaks after their answer in a linked chat:
/// a short number (`#3` or `3`) or a legacy hex prefix (`#ab123456`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ChatRef {
    Number(u64),
    Hex(String),
}

fn parse_reference(message: &str) -> (&str, Option<ChatRef>) {
    let message = message.trim();
    let Some((words, last)) = message.rsplit_once(char::is_whitespace) else {
        return (message, None);
    };
    let cleaned = last.trim_end_matches(['.', '!', ',', ';', ':']);
    if let Some(hex) = cleaned.strip_prefix('#') {
        if !hex.is_empty()
            && hex.len() <= 12
            && hex.bytes().all(|b| b.is_ascii_digit())
            && let Ok(number) = hex.parse::<u64>()
            && number > 0
        {
            return (words, Some(ChatRef::Number(number)));
        }
        if matches!(hex.len(), 8 | 32) && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return (words, Some(ChatRef::Hex(hex.to_owned())));
        }
        return (message, None);
    }
    if !cleaned.is_empty()
        && cleaned.len() <= 12
        && cleaned.bytes().all(|b| b.is_ascii_digit())
        && let Ok(number) = cleaned.parse::<u64>()
        && number > 0
    {
        return (words, Some(ChatRef::Number(number)));
    }
    (message, None)
}

fn ref_matches(reference: &ChatRef, question: &ApprovalRequest, chat_code: Option<u64>) -> bool {
    match reference {
        ChatRef::Number(number) => chat_code == Some(*number),
        ChatRef::Hex(prefix) => {
            let id = question.id.simple().to_string();
            id[..prefix.len()].eq_ignore_ascii_case(prefix)
        }
    }
}

fn which(choices: &[(ApprovalRequest, String)], said: Said, full: bool) -> Reply {
    let mut text = String::from(
        "Which question do you mean? Nothing has changed. Put the number after your answer.",
    );
    for (question, label) in choices {
        let reference = if full {
            question.id.simple().to_string()
        } else {
            label.clone()
        };
        let how = if question.state != ApprovalState::Pending {
            "This question has just closed.".to_owned()
        } else if said.allows()
            && let Some(scope) = said.scope()
            && !question.offered.contains(&scope)
        {
            format!(
                "Cannot be allowed {}. {} {}",
                said_for(scope),
                replies(question, &format!(" #{reference}")),
                ways_with_code(question, &format!(" #{reference}")),
            )
        } else {
            let mut line = replies(question, &format!(" #{reference}"));
            let needs_length = question.offered.len() > 1
                || question
                    .offered
                    .first()
                    .is_some_and(|scope| !scope.is_once());
            if needs_length {
                line.push(' ');
                line.push_str(&ways_with_code(question, &format!(" #{reference}")));
            }
            line
        };
        text.push_str(&format!("\n\n#{reference} {}\n{how}", question.prompt));
    }
    Reply::Notice(text)
}

fn wrong_words(question: &ApprovalRequest, reference: &str) -> String {
    if question.subject == QuestionSubject::Unrestricted {
        return "That switch is confirmed in Swage, not by reply, so nothing has changed."
            .to_owned();
    }
    format!(
        "That answer does not apply to #{reference}, so nothing has changed. {}",
        replies(question, &format!(" #{reference}"))
    )
}

fn closed_just_now(question: &ApprovalRequest, received_at: DateTime<Utc>) -> bool {
    if question.state == ApprovalState::Pending {
        return false;
    }
    let window_start = received_at - in_words::JUST_NOW;
    question.decided_at.is_some_and(|at| at >= window_start)
        || question
            .timeout_at
            .is_some_and(|at| at <= Utc::now() && at >= window_start)
}

/// Only a code at the end of an otherwise complete answer names a question.
/// A code that has gone away never becomes an answer to the one left.
/// Only questions actually delivered to `chat` at or before `received_at`
/// can be answered by this message.
pub(crate) async fn answer(
    state: &AppState,
    chat: &ChannelOrigin,
    session_id: Uuid,
    message: &str,
    received_at: DateTime<Utc>,
) -> Result<Option<Reply>, GatewayError> {
    let (words, reference) = parse_reference(message);
    let Some(said) = in_words::read(words) else {
        return Ok(None);
    };

    let deliveries = state
        .storage
        .chat_deliveries_for(
            chat.integration.as_metadata_value(),
            &chat.account,
            &chat.conversation,
        )
        .await?;
    // Keep only questions delivered to this chat at or before this message
    // arrived. A chat linked later has no delivery row, and a "yes" sent
    // before a question was put has `sent_at > received_at`.
    let mut delivered: Vec<(ApprovalRequest, Option<u64>)> = Vec::new();
    for (question, chat_code, sent_at) in deliveries {
        if sent_at <= received_at
            && !delivered
                .iter()
                .any(|(existing, _)| existing.id == question.id)
        {
            delivered.push((question, chat_code));
        }
    }

    // Refresh deadlines on any pending delivered questions so ones whose timer
    // has run out are settled before we inspect them.
    let pending: Vec<ApprovalRequest> = delivered
        .iter()
        .filter(|(q, _)| q.state == ApprovalState::Pending)
        .map(|(q, _)| q.clone())
        .collect();
    let still_pending = deadline::pending_questions(state, pending)
        .await
        .map_err(|error| GatewayError::RuntimeError(error.to_string()))?;
    for (question, _) in &mut delivered {
        if question.state == ApprovalState::Pending
            && !still_pending.iter().any(|open| open.id == question.id)
        {
            question.state = ApprovalState::Expired;
            if question.decided_at.is_none() {
                question.decided_at = question.timeout_at.or_else(|| Some(Utc::now()));
            }
        }
    }

    if let Some(ref_code) = reference {
        let matching: Vec<_> = delivered
            .into_iter()
            .filter(|(question, chat_code)| ref_matches(&ref_code, question, *chat_code))
            .collect();
        if matching.is_empty() {
            return Ok(Some(Reply::Notice(in_words::TOO_LATE.into())));
        }
        if matching.len() > 1 {
            let pending_matching: Vec<_> = matching
                .into_iter()
                .filter(|(q, _)| q.state == ApprovalState::Pending)
                .map(|(q, c)| {
                    let label = c.map(|n| n.to_string()).unwrap_or_else(|| hex_code(&q));
                    (q, label)
                })
                .collect();
            if pending_matching.is_empty() {
                return Ok(Some(Reply::Notice(in_words::TOO_LATE.into())));
            }
            return Ok(Some(which(&pending_matching, said, true)));
        }
        let (question, chat_code) = matching.into_iter().next().expect("single match");
        if question.state != ApprovalState::Pending {
            return Ok(Some(Reply::Notice(in_words::TOO_LATE.into())));
        }
        let label = chat_code
            .map(|n| n.to_string())
            .unwrap_or_else(|| hex_code(&question));
        return match said.addressed().to(&question) {
            Some(decision) => Ok(Some(Reply::Answer(Box::new(Answer::new(
                question, decision,
            ))))),
            None => Ok(Some(Reply::Notice(wrong_words(&question, &label)))),
        };
    }

    // No explicit code: consider every delivered question that is still open
    // or closed just before/around this message, so that if two questions were
    // open and one closed meanwhile, "allow" does not silently answer the other.
    let mut visible: Vec<(ApprovalRequest, String)> = delivered
        .into_iter()
        .filter(|(q, _)| {
            q.subject != QuestionSubject::Unrestricted
                && (q.state == ApprovalState::Pending || closed_just_now(q, received_at))
        })
        .map(|(q, c)| {
            let label = c.map(|n| n.to_string()).unwrap_or_else(|| hex_code(&q));
            (q, label)
        })
        .collect();
    visible.sort_by_key(|(q, _)| (q.owner.turn_id().is_none(), q.created_at));

    let applicable: Vec<(ApprovalRequest, String)> = visible
        .into_iter()
        .filter(|(q, _)| said.to(q).is_some())
        .collect();
    if applicable.is_empty() {
        return Ok(None);
    }

    if said.is_bare()
        && let Some(thread) = in_words::waiting_agent(state, session_id, None).await?
    {
        let mut turn_waiting = Vec::new();
        for item in &applicable {
            if item.0.state == ApprovalState::Pending
                && in_words::waits_in(state, &item.0, thread).await?
            {
                turn_waiting.push(item.clone());
            }
        }
        if turn_waiting.is_empty() {
            return Ok(None);
        }
        if turn_waiting.len() == 1 && applicable.len() == 1 {
            let (q, _) = turn_waiting.into_iter().next().expect("single");
            let decision = said.to(&q).expect("checked applicable");
            return Ok(Some(Reply::Answer(Box::new(Answer::new(q, decision)))));
        }
        return Ok(Some(which(&turn_waiting, said, false)));
    }

    if applicable.len() == 1 {
        let (question, _) = applicable.into_iter().next().expect("single");
        if question.state != ApprovalState::Pending {
            return Ok(Some(Reply::Notice(in_words::TOO_LATE.into())));
        }
        let decision = said.to(&question).expect("checked applicable");
        return Ok(Some(Reply::Answer(Box::new(Answer::new(
            question, decision,
        )))));
    }

    // Two or more questions were open (or one just closed beside another):
    // ask which one they mean rather than silently answering the remaining one.
    let pending_only: Vec<_> = applicable
        .iter()
        .filter(|(q, _)| q.state == ApprovalState::Pending)
        .cloned()
        .collect();
    if pending_only.is_empty() {
        return Ok(Some(Reply::Notice(in_words::TOO_LATE.into())));
    }
    Ok(Some(which(&pending_only, said, false)))
}

/// Say in the chat how its answer was taken.
fn taken(answered: &Answered) -> String {
    if matches!(
        answered.question.subject,
        QuestionSubject::KeepChange { .. }
    ) {
        return if answered.allowed {
            "Kept.".to_owned()
        } else if answered.keep_change_undone == Some(false) {
            "Nothing was changed back; your later choice stays.".to_owned()
        } else if answered.keep_change_undone == Some(true) {
            "It goes back to how it was.".to_owned()
        } else {
            "Your answer was recorded.".to_owned()
        };
    }
    let what = if answered.allowed {
        let lasts = lasts(
            answered.scope,
            &answered.question.subject,
            answered.question.owner,
        );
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
