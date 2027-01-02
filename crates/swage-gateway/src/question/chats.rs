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
use swage_protocol::client::delivery::{DeliveryRoutingRequest, DeliveryTarget};
use swage_protocol::client::question::{AnswerScope, OnceDuration, QuestionOwner, QuestionSubject};
use swage_storage::{ApprovalRequest, ApprovalState, ChatDeliveryStatus, ChatQuestionDelivery};
use uuid::Uuid;

use super::deadline;
use super::in_words::{self, Answer, Answered, Said};
use crate::channel_gateway::{
    ChannelOrigin, DeliveryAttribution, QuestionChatDelivery, deliver_question_to_chat,
    deliver_to_targets, origin_of_link,
};
use crate::state::AppState;

/// The chats `question` is put in.
///
/// A question belonging to a schedule with explicit channel delivery
/// destinations goes only to the linked chats named there; otherwise a
/// schedule question goes to every linked chat, and a person conversation's
/// question goes only to chats linked to that conversation.
pub(crate) async fn chats_for(
    state: &AppState,
    question: &ApprovalRequest,
) -> Result<Vec<ChannelOrigin>, GatewayError> {
    let links = state.storage.list_channel_links().await?;
    if links.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(schedule_id) = super::validity::schedule_id_of(question)
        && let Ok(Some(schedule)) = state.storage.get_schedule(schedule_id).await
        && let Ok(routing) =
            serde_json::from_value::<DeliveryRoutingRequest>(schedule.delivery_routing.clone())
    {
        let explicit_channels: Vec<ChannelOrigin> = routing
            .home_target
            .into_iter()
            .chain(routing.explicit_targets)
            .filter_map(|target| match target {
                DeliveryTarget::Channel {
                    integration,
                    account,
                    conversation,
                } => Some(ChannelOrigin {
                    integration,
                    account,
                    conversation,
                }),
                _ => None,
            })
            .collect();
        if !explicit_channels.is_empty() {
            return Ok(links
                .into_iter()
                .filter_map(|link| origin_of_link(&link).ok())
                .filter(|origin| explicit_channels.contains(origin))
                .collect());
        }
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
    let label = code_of(state, question).await;
    let text = as_text_with_code(question, &label);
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
        // Record an in-flight/uncertain delivery before sending so that a reply
        // arriving while a single-part or multipart send is still in flight
        // (or after a partial send times out) already sees this question as
        // uncertain from the start of sending and cannot silently answer an
        // earlier question instead.
        let started_at = Utc::now();
        if let Err(error) = state
            .storage
            .record_chat_delivery_outcome(
                question.id,
                chat.integration.as_metadata_value(),
                &chat.account,
                &chat.conversation,
                started_at,
                ChatDeliveryStatus::Uncertain,
                None,
            )
            .await
        {
            tracing::warn!(
                approval_id = %question.id,
                %error,
                "could not record in-flight chat delivery of question; skipping chat send"
            );
            continue;
        }
        let outcome = deliver_question_to_chat(
            state,
            session_id,
            attribution,
            &chat.home_target(),
            &text,
            Some(crate::telegram::ChatQuestion::Permission {
                id: question.id,
                label: &label,
            }),
        )
        .await;
        match outcome {
            QuestionChatDelivery::Delivered {
                external_message_ids,
            } => {
                // Transports with receipts have already committed each part,
                // including completion, before returning from the send.
                if !external_message_ids.is_empty() {
                    continue;
                }
                let delivered_at = Utc::now();
                if let Err(error) = state
                    .storage
                    .record_chat_delivery_parts(
                        question.id,
                        chat.integration.as_metadata_value(),
                        &chat.account,
                        &chat.conversation,
                        started_at,
                        delivered_at,
                        ChatDeliveryStatus::Delivered,
                        external_message_ids,
                    )
                    .await
                {
                    tracing::warn!(approval_id = %question.id, %error, "could not record confirmed chat delivery of question");
                }
            }
            QuestionChatDelivery::Uncertain => {
                // Keep the Uncertain record anchored at `started_at` so a reply
                // sent between parts before timeout still sees this question as
                // ambiguous alongside any earlier question.
                tracing::warn!(
                    approval_id = %question.id,
                    "a question's delivery to a linked chat could not be confirmed"
                );
            }
            QuestionChatDelivery::Failed(error) => {
                tracing::warn!(approval_id = %question.id, %error, "a question could not be sent to a linked chat");
                if let Err(remove_error) = state
                    .storage
                    .remove_chat_delivery(
                        question.id,
                        chat.integration.as_metadata_value(),
                        &chat.account,
                        &chat.conversation,
                    )
                    .await
                {
                    tracing::warn!(
                        approval_id = %question.id,
                        error = %remove_error,
                        "could not remove failed chat delivery record"
                    );
                }
            }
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

#[cfg(test)]
/// The question as a chat shows it, with its stored short speakable code.
async fn text_of(state: &AppState, question: &ApprovalRequest) -> String {
    let label = code_of(state, question).await;
    as_text_with_code(question, &label)
}

/// The question as a chat shows it, with the words that answer it.
pub(crate) fn as_text_with_code(question: &ApprovalRequest, label: &str) -> String {
    let mut text = format!("#{label} {}\n\n{}", question.prompt, replies(question, ""));
    if explain_duration(question) {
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

fn explain_duration(question: &ApprovalRequest) -> bool {
    match question.offered.as_slice() {
        [] => false,
        [AnswerScope::Once] => question.once_duration().is_some(),
        _ => true,
    }
}

/// How far each yes in words reaches, where a question offers these.
pub(super) fn ways_to_allow(question: &ApprovalRequest) -> String {
    ways_with_code(question, "")
}

fn ways_with_code(question: &ApprovalRequest, suffix: &str) -> String {
    let [plain, others @ ..] = question.offered.as_slice() else {
        return String::new();
    };
    let duration = question.once_duration();
    let mut how = format!("“Allow” is {}.", lasts(*plain, duration));
    if !others.is_empty() {
        let others: Vec<_> = others
            .iter()
            .map(|scope| {
                let words = format!("“allow {}”", said_for(*scope));
                if scope.is_once() && duration.is_some() {
                    format!("{words} ({})", lasts(*scope, duration))
                } else {
                    words
                }
            })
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

/// The duration shown both with the question and when confirming a yes.
fn lasts(scope: AnswerScope, duration: Option<OnceDuration>) -> &'static str {
    match (scope, duration) {
        (AnswerScope::Once, Some(OnceDuration::Command)) => "for this command",
        (AnswerScope::Once, Some(OnceDuration::Action)) => "for this action",
        (AnswerScope::Once, Some(OnceDuration::Turn)) => "until the agent has finished this turn",
        (AnswerScope::Once, Some(OnceDuration::ResumedTurn)) => "for the turn your answer starts",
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

pub(crate) struct ChatAnswer {
    pub(super) answer: Answer,
    chat: ChannelOrigin,
}

/// A reply is consumed from the inbox before any decision is made, including
/// when all we do is ask which question the person meant.
pub(crate) enum Reply {
    Answer(Box<ChatAnswer>),
    Notice(String),
}

impl Reply {
    fn answer(
        question: ApprovalRequest,
        decision: Result<swage_protocol::client::approval::ApprovalDecision, String>,
        chat: &ChannelOrigin,
    ) -> Self {
        Self::Answer(Box::new(ChatAnswer {
            answer: Answer::new(question, decision),
            chat: chat.clone(),
        }))
    }

    pub(crate) async fn give_discarding(
        self,
        state: &AppState,
        discard_inbox_id: Option<Uuid>,
    ) -> Result<String, GatewayError> {
        match self {
            Self::Notice(text) => Ok(text),
            Self::Answer(reply) => match reply
                .answer
                .give_discarding(
                    state,
                    Some(swage_storage::model::ChatAnswerSource {
                        chat: swage_storage::PendingChannelOrigin {
                            integration: reply.chat.integration.as_metadata_value().to_owned(),
                            account: reply.chat.account,
                            conversation: reply.chat.conversation,
                        },
                        inbox_id: discard_inbox_id,
                    }),
                )
                .await?
            {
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
            "This question is already closed.".to_owned()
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
        } else if said.allows()
            && let Some(scope) = said.scope()
            && question.offered.contains(&scope)
        {
            let mut line = format!(
                "Reply “allow {} #{reference}” or “don’t allow #{reference}”.",
                said_for(scope)
            );
            if explain_duration(question) {
                line.push(' ');
                line.push_str(&ways_with_code(question, &format!(" #{reference}")));
            }
            line
        } else {
            let mut line = replies(question, &format!(" #{reference}"));
            if explain_duration(question) {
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

/// When a message was written in a chat, as far as the chat tells.
#[derive(Clone, Copy)]
pub(crate) struct Written {
    received_at: DateTime<Utc>,
    sent_at: Option<DateTime<Utc>>,
    message_id: Option<i64>,
}

impl Written {
    pub(crate) fn at(self) -> DateTime<Utc> {
        self.sent_at.unwrap_or(self.received_at)
    }

    /// Whether a question had begun to appear in the chat by then, be it only
    /// its first part or a send that was never confirmed.
    pub(crate) fn may_have_seen(self, started_at: DateTime<Utc>, message_ids: &[i64]) -> bool {
        if let (Some(first), Some(written)) = (message_ids.first(), self.message_id) {
            return written > *first;
        }
        match self.sent_at {
            Some(at) => at.timestamp() >= started_at.timestamp(),
            None => started_at <= self.received_at,
        }
    }

    /// The last of the messages a question came in that the person had then.
    pub(crate) fn last_seen(self, message_ids: &[i64]) -> Option<i64> {
        message_ids
            .iter()
            .rfind(|id| self.message_id.is_none_or(|written| **id < written))
            .copied()
    }

    /// Whether words written then may be meant for a question that closed at
    /// `closed_at`.
    pub(crate) fn just_after(self, closed_at: DateTime<Utc>) -> bool {
        closed_at >= self.at() - in_words::JUST_NOW
    }
}

fn delivery_order(a: &ChatQuestionDelivery, b: &ChatQuestionDelivery) -> std::cmp::Ordering {
    if let (Some(a_id), Some(b_id)) = (a.external_message_ids.last(), b.external_message_ids.last())
        && a_id != b_id
    {
        return a_id.cmp(b_id);
    }
    (a.sent_at, a.started_at, a.question.created_at).cmp(&(
        b.sent_at,
        b.started_at,
        b.question.created_at,
    ))
}

fn closed_just_now(question: &ApprovalRequest, written: Written) -> bool {
    question.state != ApprovalState::Pending
        && (question.decided_at.is_some_and(|at| written.just_after(at))
            || question
                .timeout_at
                .is_some_and(|at| at <= Utc::now() && written.just_after(at)))
}

/// What a person is told when they reply to a question whose chat delivery
/// could not be confirmed (for example after a timeout, redirect or partial
/// chunk failure).
const DELIVERY_UNCERTAIN: &str = "That question’s delivery to this chat could not be confirmed, \
     so your answer changed nothing. Answer it in Swage.";

/// Whether an inbound message was sent strictly after `delivery` completely
/// finished arriving in the chat, so it may answer `delivery`.
fn reply_after_complete_delivery(
    delivery: &ChatQuestionDelivery,
    received_at: DateTime<Utc>,
    sent_at: Option<DateTime<Utc>>,
    external_message_id: Option<i64>,
) -> bool {
    if delivery.status != ChatDeliveryStatus::Delivered {
        return false;
    }
    if let (Some(delivery_msg_id), Some(inbound_msg_id)) = (
        delivery.external_message_ids.last().copied(),
        external_message_id,
    ) {
        return inbound_msg_id > delivery_msg_id;
    }
    match sent_at {
        // Platform timestamps such as Telegram `date` have 1-second resolution;
        // without a delivery message id, require a strictly later second than
        // when delivery finished so a message sent in the same second before
        // delivery completed cannot pass.
        Some(platform_sent_at) => platform_sent_at.timestamp() > delivery.sent_at.timestamp(),
        None => delivery.sent_at <= received_at,
    }
}

/// Whether the reply is known to have landed between the first and final
/// chunks of a multipart delivery.
fn reply_between_multipart_chunks(
    delivery: &ChatQuestionDelivery,
    external_message_id: Option<i64>,
) -> bool {
    matches!(
        (
            delivery.external_message_ids.first().copied(),
            delivery.external_message_ids.last().copied(),
            external_message_id,
        ),
        (Some(first_id), Some(last_id), Some(inbound_id))
            if first_id < last_id && inbound_id > first_id && inbound_id <= last_id
    )
}

#[cfg(test)]
pub(crate) async fn answer(
    state: &AppState,
    chat: &ChannelOrigin,
    session_id: Uuid,
    message: &str,
    received_at: DateTime<Utc>,
) -> Result<Option<Reply>, GatewayError> {
    answer_with_origin_meta(
        state,
        chat,
        session_id,
        message,
        received_at,
        None,
        None,
        None,
    )
    .await
}

/// Only questions completely delivered before the message and still meant
/// for this chat can take an answer. Every reference must name the same
/// question, whether given by replying to its message or typing its code.
pub(crate) async fn answer_with_origin_meta(
    state: &AppState,
    chat: &ChannelOrigin,
    session_id: Uuid,
    message: &str,
    received_at: DateTime<Utc>,
    sent_at: Option<DateTime<Utc>>,
    external_message_id: Option<i64>,
    reply_to_message_id: Option<i64>,
) -> Result<Option<Reply>, GatewayError> {
    let (words, reference) = parse_reference(message);
    let Some(said) = in_words::read(words) else {
        return Ok(None);
    };
    let written = Written {
        received_at,
        sent_at,
        message_id: external_message_id,
    };

    let deliveries = state
        .storage
        .chat_delivery_records_for(
            chat.integration.as_metadata_value(),
            &chat.account,
            &chat.conversation,
        )
        .await?;
    // A reply to an ordinary message belongs to the agent, whatever
    // words it uses. Check the actual message before filtering for timing
    // and eligibility: a question that no longer fits is still a question.
    if let Some(id) = reply_to_message_id
        && reference.is_none()
        && !deliveries
            .iter()
            .any(|d| d.external_message_ids.contains(&id))
    {
        return Ok(None);
    }
    // Keep every question that had started arriving in this chat before this
    // message was sent, recording both whether it is still meant for this chat
    // and whether it had completely finished arriving before the message.
    // Questions no longer meant for this chat (for instance after relinking)
    // or still arriving (in-flight, uncertain, or between multipart chunks)
    // cannot be answered, but still block an unqualified reply from silently
    // landing on another question open beside them.
    let mut delivered: Vec<(ChatQuestionDelivery, bool, bool)> = Vec::new();
    for delivery in deliveries {
        // A native reply names one message in this chat. A typed code
        // can narrow that choice further, never redirect it.
        if reply_to_message_id.is_some_and(|id| !delivery.external_message_ids.contains(&id)) {
            continue;
        }
        if reply_to_message_id.is_none()
            && !written.may_have_seen(delivery.started_at, &delivery.external_message_ids)
        {
            continue;
        }
        if delivered
            .iter()
            .any(|(existing, _, _)| existing.question.id == delivery.question.id)
        {
            continue;
        }
        let completely_delivered =
            reply_after_complete_delivery(&delivery, received_at, sent_at, external_message_id);
        let still_for_chat = chats_for(state, &delivery.question).await?.contains(chat);
        delivered.push((delivery, still_for_chat, completely_delivered));
    }

    // Refresh deadlines on any pending delivered questions so ones whose timer
    // has run out are settled before we inspect them.
    let pending: Vec<ApprovalRequest> = delivered
        .iter()
        .filter(|(d, _, _)| d.question.state == ApprovalState::Pending)
        .map(|(d, _, _)| d.question.clone())
        .collect();
    let still_pending = deadline::pending_questions(state, pending)
        .await
        .map_err(|error| GatewayError::RuntimeError(error.to_string()))?;
    for (delivery, _, _) in &mut delivered {
        if delivery.question.state == ApprovalState::Pending
            && !still_pending
                .iter()
                .any(|open| open.id == delivery.question.id)
        {
            delivery.question.state = ApprovalState::Expired;
            if delivery.question.decided_at.is_none() {
                delivery.question.decided_at =
                    delivery.question.timeout_at.or_else(|| Some(Utc::now()));
            }
        }
    }

    // A plain yes or no could as well answer an agent's question, and so
    // could "keep it". The chat goes on showing one that has closed, so weigh
    // what it showed the person as they wrote. Only a # or a native reply
    // names the request to Swage.
    let named = reply_to_message_id.is_some()
        || reference.is_some()
            && message
                .split_whitespace()
                .last()
                .is_some_and(|word| word.starts_with('#'));
    let asked = if said.fits_an_agents_question() && !named {
        crate::agent_questions::chats::shown_to(state, chat, written).await?
    } else {
        Vec::new()
    };

    if reference.is_some() || reply_to_message_id.is_some() {
        let matching: Vec<_> = delivered
            .into_iter()
            .filter(|(d, still_for_chat, _)| {
                *still_for_chat
                    && reference
                        .as_ref()
                        .is_none_or(|code| ref_matches(code, &d.question, d.chat_code))
            })
            .map(|(d, _, completely_delivered)| (d, completely_delivered))
            .collect();
        if matching.is_empty() {
            let notice = if reply_to_message_id.is_some() {
                "Your reply does not match a question in that message. Nothing has changed. Send a new message with the question number."
            } else {
                in_words::TOO_LATE
            };
            return Ok(Some(Reply::Notice(notice.into())));
        }
        if matching.len() > 1 {
            let pending_matching: Vec<_> = matching
                .into_iter()
                .filter(|(d, completely_delivered)| {
                    *completely_delivered && d.question.state == ApprovalState::Pending
                })
                .map(|(d, _)| {
                    let label = d
                        .chat_code
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| hex_code(&d.question));
                    (d.question, label)
                })
                .collect();
            if pending_matching.is_empty() {
                return Ok(Some(Reply::Notice(in_words::TOO_LATE.into())));
            }
            return Ok(Some(which(&pending_matching, said, true)));
        }
        let (delivery, completely_delivered) = matching.into_iter().next().expect("single match");
        if !completely_delivered {
            return Ok(Some(Reply::Notice(DELIVERY_UNCERTAIN.into())));
        }
        let question = delivery.question;
        if question.state != ApprovalState::Pending {
            return Ok(Some(Reply::Notice(in_words::TOO_LATE.into())));
        }
        let label = delivery
            .chat_code
            .map(|n| n.to_string())
            .unwrap_or_else(|| hex_code(&question));
        if let Some(ChatRef::Number(_)) = reference
            && asked.iter().any(|q| {
                (q.current && (!q.answered_here || q.open_then))
                    || (!q.answered_here
                        && q.below(
                            delivery.external_message_ids.last().copied(),
                            delivery.sent_at,
                        ))
            })
        {
            return Ok(Some(Reply::Notice(format!(
                "That could answer the agent’s question as well, so nothing has changed. {}",
                replies(&question, &format!(" #{label}"))
            ))));
        }
        return match said.addressed().to(&question) {
            Some(decision) => Ok(Some(Reply::answer(question, decision, chat))),
            None => Ok(Some(Reply::Notice(wrong_words(&question, &label)))),
        };
    }

    // No explicit reference: consider every delivered (or in-flight/overlapping)
    // question that is still open or closed/withdrawn just before/around this
    // message — including ones no longer meant for this chat after relinking —
    // plus the latest fitting question shown to this chat if it closed
    // elsewhere (withdrawn, expired, or answered in Swage) rather than from
    // this chat, however long ago it closed, so a bare answer never passes over
    // a closed later question onto an earlier open one.
    let fits_said = |d: &ChatQuestionDelivery| {
        d.question.subject != QuestionSubject::Unrestricted
            && (said.to(&d.question).is_some()
                || (d.question.offered.is_empty() && said.matches_question_kind(&d.question)))
    };
    let latest_closed_elsewhere: Option<Uuid> = delivered
        .iter()
        // An answer given here clears only its own question. It cannot
        // hide a previous question that closed elsewhere.
        .filter(|(d, _, _)| !d.answered_here && fits_said(d))
        .max_by(|(a, _, _), (b, _, _)| delivery_order(a, b))
        .filter(|(d, _, _)| d.question.state != ApprovalState::Pending)
        .map(|(d, _, _)| d.question.id);

    let mut visible: Vec<(ChatQuestionDelivery, bool, bool, String)> = delivered
        .into_iter()
        .filter(|(d, _, _)| {
            d.question.subject != QuestionSubject::Unrestricted
                && (d.question.state == ApprovalState::Pending
                    || closed_just_now(&d.question, written)
                    || latest_closed_elsewhere == Some(d.question.id))
        })
        .map(|(d, still_for_chat, completely_delivered)| {
            let label = d
                .chat_code
                .map(|n| n.to_string())
                .unwrap_or_else(|| hex_code(&d.question));
            (d, still_for_chat, completely_delivered, label)
        })
        .collect();
    visible
        .sort_by_key(|(d, _, _, _)| (d.question.owner.turn_id().is_none(), d.question.created_at));

    let applicable: Vec<(ChatQuestionDelivery, bool, bool, String)> = visible
        .into_iter()
        .filter(|(d, _, _, _)| fits_said(d))
        .collect();
    let waiting: Vec<_> = applicable
        .iter()
        .filter(|(d, still_for_chat, _, _)| {
            *still_for_chat && d.question.state == ApprovalState::Pending
        })
        .collect();
    let permission_waits = !waiting.is_empty();
    // One that is no longer for this chat still keeps the words from a
    // request for permission beside it.
    if let Some(question) = asked
        .iter()
        .filter(|q| {
            q.current
                && (!q.answered_here || q.open_then)
                && (permission_waits || q.for_chat && said.is_bare())
        })
        .max_by_key(|q| q.open && q.for_chat)
    {
        if !permission_waits
            && !question.open_then
            && in_words::waiting_agent(state, session_id, None)
                .await?
                .is_some()
        {
            // The agent has since asked something in its reply.
            return Ok(None);
        }
        let question = if question.open && question.for_chat {
            "Reply to the agent’s question directly or put its #q code first."
        } else if question.open {
            "That question is no longer for this chat, so nothing has changed."
        } else {
            "The agent’s question has closed, so nothing has changed."
        };
        let changes: Vec<_> = waiting
            .iter()
            .filter(|(d, _, _, _)| matches!(d.question.subject, QuestionSubject::KeepChange { .. }))
            .collect();
        let permission = if let [(change, _, _, label)] = changes[..]
            && waiting.len() == 1
        {
            format!(
                "About the change Swage asks you to keep: {}",
                replies(&change.question, &format!(" #{label}"))
            )
        } else if permission_waits {
            "For permission use “allow” or “don’t allow”.".into()
        } else {
            "You can still send a message.".into()
        };
        return Ok(Some(Reply::Notice(format!("{question} {permission}"))));
    }
    // However long ago it closed, nothing in the chat says so. Never pass
    // over one shown since to a request for permission above it.
    let passes_over = |delivery: &ChatQuestionDelivery| {
        asked.iter().any(|q| {
            !q.answered_here
                && q.below(
                    delivery.external_message_ids.last().copied(),
                    delivery.sent_at,
                )
        })
    };
    // If nothing applicable is still meant for this chat (for instance after
    // relinking to a fresh conversation with no open questions), treat the
    // message as ordinary conversation input rather than answering old work.
    if applicable.is_empty() || !applicable.iter().any(|(_, still, _, _)| *still) {
        return Ok(None);
    }

    let closed_for_chat: Vec<(ApprovalRequest, String)> = applicable
        .iter()
        .filter(|(d, still_for_chat, _, _)| {
            (*still_for_chat || latest_closed_elsewhere == Some(d.question.id))
                && d.question.state != ApprovalState::Pending
        })
        .map(|(d, _, _, label)| (d.question.clone(), label.clone()))
        .collect();

    if said.is_bare()
        && let Some(thread) = in_words::waiting_agent(state, session_id, None).await?
    {
        let mut turn_waiting = Vec::new();
        for (delivery, still_for_chat, completely_delivered, label) in &applicable {
            if *still_for_chat
                && *completely_delivered
                && delivery.question.state == ApprovalState::Pending
                && in_words::waits_in(state, &delivery.question, thread).await?
            {
                turn_waiting.push((delivery.question.clone(), label.clone()));
            }
        }
        if turn_waiting.is_empty() {
            return Ok(None);
        }
        if turn_waiting.len() == 1 && applicable.len() == 1 && !passes_over(&applicable[0].0) {
            let (q, _) = turn_waiting.into_iter().next().expect("single");
            let decision = said.to(&q).expect("checked applicable");
            return Ok(Some(Reply::answer(q, decision, chat)));
        }
        let mut shown = turn_waiting;
        shown.extend(closed_for_chat);
        return Ok(Some(which(&shown, said, false)));
    }

    if applicable.len() == 1 {
        let (delivery, _, completely_delivered, label) =
            applicable.into_iter().next().expect("single");
        if !completely_delivered {
            if delivery.status == ChatDeliveryStatus::Uncertain
                || reply_between_multipart_chunks(&delivery, external_message_id)
            {
                return Ok(Some(Reply::Notice(DELIVERY_UNCERTAIN.into())));
            }
            return Ok(None);
        }
        if delivery.question.state != ApprovalState::Pending {
            if said.is_bare() && !closed_just_now(&delivery.question, written) {
                return Ok(None);
            }
            return Ok(Some(Reply::Notice(in_words::TOO_LATE.into())));
        }
        let Some(decision) = said.to(&delivery.question) else {
            return Ok(Some(Reply::Notice(in_words::TOO_LATE.into())));
        };
        if passes_over(&delivery) {
            return Ok(Some(which(&[(delivery.question, label)], said, false)));
        }
        return Ok(Some(Reply::answer(delivery.question, decision, chat)));
    }

    // Two or more questions were open (or a later question closed elsewhere,
    // closed just now, belonged to the chat before relinking, or had
    // uncertain/overlapping delivery beside another): ask which confirmed
    // question still meant for this chat they mean rather than silently
    // answering the remaining one.
    let pending_confirmed: Vec<_> = applicable
        .iter()
        .filter(|(d, still_for_chat, completely_delivered, _)| {
            *still_for_chat && *completely_delivered && d.question.state == ApprovalState::Pending
        })
        .map(|(d, _, _, label)| (d.question.clone(), label.clone()))
        .collect();
    if pending_confirmed.is_empty() {
        let any_uncertain =
            applicable
                .iter()
                .any(|(d, still_for_chat, completely_delivered, _)| {
                    *still_for_chat
                        && (!completely_delivered || d.status == ChatDeliveryStatus::Uncertain)
                });
        return Ok(Some(Reply::Notice(if any_uncertain {
            DELIVERY_UNCERTAIN.into()
        } else {
            in_words::TOO_LATE.into()
        })));
    }
    let mut shown = pending_confirmed;
    shown.extend(closed_for_chat);
    Ok(Some(which(&shown, said, false)))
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
        let lasts = lasts(answered.scope, answered.question.once_duration());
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
