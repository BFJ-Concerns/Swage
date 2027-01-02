//! Linked chats keep the wording and message identity of each delivered
//! copy. A reference to a question about the work never selects a grant.

use crate::{
    channel_gateway::{
        ChannelOrigin, DeliveryAttribution, QuestionChatDelivery, channel_origin,
        deliver_question_to_chat, origin_of_link,
    },
    question::chats::Written,
    resumption::schedule_routing_of_turn,
    schedule,
    state::AppState,
    telegram::ChatQuestion,
};
use chrono::{DateTime, Duration, Utc};
use std::sync::atomic::Ordering;
use swage_core::GatewayError;
use swage_protocol::client::agent_question::{AgentQuestion, PersonAnswer, RespondToQuestion};
use swage_storage::{
    PendingChannelOrigin,
    agent_questions::{Change, ChatCopy, QuestionLink, QuestionRoute, Record, Scope},
    model::{ChannelInboundMessage, ChatAnswerSource},
};
use uuid::Uuid;

fn reference(id: Uuid, revision: u32) -> String {
    format!("#q{:.8}-{revision}", id.simple().to_string())
}

fn message(view: &AgentQuestion) -> String {
    let status = if view.waiting {
        "Waiting for you"
    } else {
        "Optional"
    };
    let mut lines = vec![format!("{status} · {}", view.wording.question)];
    for (i, suggestion) in view.wording.suggestions.iter().enumerate() {
        let advised = if i == 0 { " (recommended)" } else { "" };
        lines.push(format!(
            "{}. {}{advised} — {}",
            i + 1,
            suggestion.label,
            suggestion.explanation
        ));
    }
    let what = if view.wording.suggestions.is_empty() {
        "your answer"
    } else if view.wording.multiple {
        "numbers separated by commas or your own words"
    } else {
        "a number or your own words"
    };
    lines.push(format!(
        "Reply to this message or start with the question code above followed by {what}. Write “you decide” to leave it to the agent."
    ));
    lines.join("\n")
}

/// Put the question in every chat that is to have it.
pub(super) fn tell_of(state: &AppState, row: &Record) {
    send(state, row, row.route.links.clone());
}

/// Send the question whole to each chat that stopping left with a part of it,
/// or with none.
pub(super) fn finish_telling(state: &AppState, row: &Record) {
    let mut owed = row.route.links.clone();
    owed.retain(|link| !row.whole_in(&link.chat));
    if !owed.is_empty() {
        send(state, row, owed);
    }
}

fn send(state: &AppState, row: &Record, links: Vec<QuestionLink>) {
    let gateway = state.clone();
    let row = row.clone();
    state.sends.spawn(async move {
        if let Err(error) = tell(&gateway, &row, &links).await {
            tracing::warn!(%error, question = %row.view.id, "could not send question to linked chats");
        }
    });
}

/// Capture both sides of a reporting link. The conversation a chat talks to
/// need not be the one the schedule runs in.
pub(super) async fn route(
    state: &AppState,
    session: Uuid,
    turn: Uuid,
) -> Result<QuestionRoute, GatewayError> {
    let schedules = schedule_routing_of_turn(state, turn).await?;
    // A follow-up question in the same work keeps the original audience.
    // Keep withdrawn links too, so their addresses cannot become ordinary
    // schedule destinations when this next question is answered.
    if let Some(sources) = state.storage.admitted_queued_sources(turn).await?
        && let Some(links) = swage_storage::QueuedTurnOptions::carried_on(&sources).question_links
    {
        return Ok(QuestionRoute { schedules, links });
    }
    let mut links = Vec::new();
    for link in state.storage.list_channel_links().await? {
        let chat = origin_of_link(&link)?;
        if schedules.is_empty() {
            if link.session_id != Some(session) {
                continue;
            }
        } else if !reports_to(state, &schedules, &chat).await? {
            continue;
        }
        links.push(QuestionLink {
            chat: address(&chat),
            asking_session: link.session_id.filter(|id| *id == session),
            linked_at: link.linked_at,
            topic_id: link.topic_id,
            agent_id: link.agent_id,
        });
    }
    Ok(QuestionRoute { schedules, links })
}

async fn reports_to(
    state: &AppState,
    schedules: &[swage_storage::ResumedScheduleRouting],
    chat: &ChannelOrigin,
) -> Result<bool, GatewayError> {
    let target = chat.home_target();
    for run in schedules {
        if let Some(routing) = &run.delivery_routing
            && schedule::routing_targets(routing)?.contains(&target)
            && schedule::output_targets(state, run.schedule_id)
                .await?
                .contains(&target)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn entitled(
    state: &AppState,
    row: &Record,
    chat: &PendingChannelOrigin,
) -> Result<bool, GatewayError> {
    let Some(link) = row.route.links.iter().find(|link| &link.chat == chat) else {
        return Ok(false);
    };
    if !row.route.schedules.is_empty()
        && !reports_to(state, &row.route.schedules, &channel_origin(chat)?).await?
    {
        return Ok(false);
    }
    Ok(crate::channel_gateway::still_linked(state, link).await?
        && !state
            .turn_ownership
            .session(row.view.session_id)
            .is_stopping(row.view.turn_id)
            .await)
}

fn address(origin: &ChannelOrigin) -> PendingChannelOrigin {
    PendingChannelOrigin {
        integration: origin.integration.as_metadata_value().into(),
        account: origin.account.clone(),
        conversation: origin.conversation.clone(),
    }
}

/// The next start sends what shutdown leaves unsent.
fn shutting_down(state: &AppState) -> bool {
    state.turn_shutdown_started.load(Ordering::Acquire)
}

async fn tell(state: &AppState, row: &Record, links: &[QuestionLink]) -> Result<(), GatewayError> {
    let view = &row.view;
    for link in links {
        if shutting_down(state) {
            return Ok(());
        }
        if !entitled(state, row, &link.chat).await? {
            continue;
        }
        let chat = channel_origin(&link.chat)?;
        let target = chat.home_target();
        let copy = ChatCopy {
            pending: None,
            chat: address(&chat),
            revision: view.revision,
            started_at: Utc::now(),
            delivered_at: None,
            message_ids: Vec::new(),
        };
        let Ok(rows) = state
            .storage
            .change_agent_questions(Change::Chat { id: view.id, copy })
            .await?
        else {
            return Ok(());
        };
        let copy = rows[0].chats.len() - 1;
        let label = reference(view.id, view.revision);
        let prior = rows[0].chats[..copy]
            .iter()
            .filter(|c| c.chat == link.chat && c.revision == view.revision && c.begun())
            .count();
        // Distinguish repeated sends of identical wording, even the first
        // part of a long question, if a native reply supplies the receipt.
        let heading = if prior == 0 {
            label.clone()
        } else {
            format!("{label} · Copy {}", prior + 1)
        };
        let content = format!("{heading}\n{}", message(view));
        let attribution = DeliveryAttribution {
            turn_id: Some(view.turn_id),
            ..Default::default()
        };
        match deliver_question_to_chat(
            state,
            view.session_id,
            attribution,
            &target,
            &content,
            Some(ChatQuestion::Agent { id: view.id, copy }),
        )
        .await
        {
            QuestionChatDelivery::Delivered {
                external_message_ids,
            } => {
                if external_message_ids.is_empty() {
                    // Telegram confirms each part as it goes.
                    let _ = state
                        .storage
                        .change_agent_questions(Change::Received {
                            id: view.id,
                            copy,
                            receipt: None,
                        })
                        .await?;
                }
            }
            QuestionChatDelivery::Failed(error) => {
                tracing::warn!(%error, question = %view.id, "question delivery failed");
                let _ = state
                    .storage
                    .change_agent_questions(Change::NotSent { id: view.id, copy })
                    .await?;
            }
            QuestionChatDelivery::Uncertain => {
                tracing::warn!(question = %view.id, "question delivery uncertain")
            }
        }
    }
    Ok(())
}

fn withdrawn() -> GatewayError {
    GatewayError::DeliveryFailed("The question closed or this chat no longer receives it.".into())
}

/// The token lookup or the preceding part may have taken time.
pub(crate) async fn sending(
    state: &AppState,
    id: Uuid,
    copy: usize,
    digest: [u8; 48],
    last: bool,
) -> Result<(), GatewayError> {
    if shutting_down(state) {
        return Err(GatewayError::DeliveryFailed(
            "Swage is closing. It sends the whole question again when it next starts.".into(),
        ));
    }
    let rows = state.storage.agent_questions(Scope::One(id)).await?;
    let Some(row) = rows.first().filter(|row| row.open()) else {
        return Err(withdrawn());
    };
    let Some(chat) = row.chats.get(copy) else {
        return Err(withdrawn());
    };
    if !entitled(state, row, &chat.chat).await? {
        return Err(withdrawn());
    }
    let part = swage_storage::agent_questions::PendingPart {
        digest: digest.to_vec(),
        last,
        started_at: Utc::now(),
    };
    state
        .storage
        .change_agent_questions(Change::Sending { id, copy, part })
        .await?
        .map_err(|_| withdrawn())?;
    Ok(())
}

pub(crate) async fn received(
    state: &AppState,
    id: Uuid,
    copy: usize,
    digest: [u8; 48],
    message: i64,
) -> Result<(), GatewayError> {
    state
        .storage
        .change_agent_questions(Change::Received {
            id,
            copy,
            receipt: Some((digest.to_vec(), message)),
        })
        .await?
        .map_err(|_| withdrawn())?;
    Ok(())
}

/// Only the bot's marked original text, in the same chat, can supply a
/// missing receipt. A reply to an earlier part never confirms a later one.
pub(crate) async fn recover(
    state: &AppState,
    chat: &PendingChannelOrigin,
    digest: [u8; 48],
    message: i64,
) -> Result<(), GatewayError> {
    let rows = state
        .storage
        .agent_questions(Scope::Chat(chat.clone()))
        .await?;
    let mut pending = None;
    for row in rows {
        for (copy, sent) in row
            .chats
            .iter()
            .enumerate()
            .filter(|(_, c)| &c.chat == chat)
        {
            if sent.message_ids.contains(&message) {
                return Ok(());
            }
            if sent.pending.as_ref().is_some_and(|p| p.digest == digest)
                && pending.replace((row.view.id, copy)).is_some()
            {
                return Ok(());
            }
        }
    }
    if let Some((id, copy)) = pending {
        received(state, id, copy, digest, message).await?;
    }
    Ok(())
}

fn read(text: &str, choices: bool) -> Option<PersonAnswer> {
    if text.is_empty() {
        return None;
    }
    if text.eq_ignore_ascii_case("you decide") {
        return Some(PersonAnswer::UseJudgement);
    }
    if choices
        && text
            .chars()
            .all(|c| c.is_ascii_digit() || c == ',' || c.is_whitespace())
    {
        let indices = text
            .split(',')
            .map(|n| n.trim().parse::<u32>().ok()?.checked_sub(1))
            .collect::<Option<Vec<_>>>()?;
        return Some(PersonAnswer::Choices { indices });
    }
    Some(PersonAnswer::Text { text: text.into() })
}

/// Match a complete code at the start, including one in brackets or
/// quotes. A longer word or an ordinary hashtag is still a message.
fn code_and_answer(text: &str) -> Option<(&str, &str)> {
    static CODE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r#"^([\p{Ps}\p{Pi}"'`*<]*)"#,
            r"(#[qQ][[:xdigit:]]{8}-([0-9]+))\b",
        ))
        .expect("valid question code pattern")
    });
    static CLOSING: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"^[\p{Pe}\p{Pf}"'`*>]"#).expect("valid closing mark pattern")
    });
    let (matched, [opened, code, revision]) = CODE.captures(text)?.extract();
    if revision.parse::<u32>().ok()? == 0 {
        return None;
    }
    let mut rest = &text[matched.len()..];
    for _ in opened.chars() {
        if let Some(mark) = CLOSING.find(rest) {
            rest = &rest[mark.end()..];
        }
    }
    Some((code, after_separator(rest)))
}

/// The answer as the person wrote it, less the one mark that can stand
/// between it and the code. A mark that could begin the answer, as in ".5",
/// "../reports" or "-5", belongs to it.
fn after_separator(rest: &str) -> &str {
    const MARKS: &[char] = &[
        '.', ',', ';', ':', '!', '?', '…', '。', '，', '；', '：', '！', '？',
    ];
    if rest.chars().all(|c| MARKS.contains(&c)) {
        return "";
    }
    let ends_word = |rest: &str| rest.is_empty() || rest.starts_with(char::is_whitespace);
    let separates = |mark: char, after: &str| match mark {
        ',' | ';' | ':' | '。' | '，' | '；' | '：' | '！' | '？' => true,
        '.' | '!' | '?' | '…' | ')' | ']' => ends_word(after),
        _ => false,
    };
    let mut after = rest.chars();
    if let Some(mark) = after.next()
        && separates(mark, after.as_str())
    {
        return after.as_str().trim_start();
    }
    // A dash on a line of its own begins a list, not the answer.
    rest.trim_start_matches([' ', '\t'])
        .strip_prefix(['-', '–', '—'])
        .filter(|after| ends_word(after))
        .unwrap_or(rest)
        .trim_start()
}

/// Only called for an original marked by this bot in this chat. The
/// inbox keeps this fact without retaining the quoted question.
pub(crate) fn marked_question(body: &str) -> bool {
    let heading = body.lines().next().unwrap_or_default();
    let label = heading
        .strip_prefix("Part ")
        .and_then(|rest| rest.split_once(" · "))
        .map_or(heading, |(_, label)| label);
    label.starts_with("Question · ") || code_and_answer(label).is_some()
}

/// An agent's question as the person had it in a chat when they wrote there.
pub(crate) struct Shown {
    last_message: Option<i64>,
    at: DateTime<Utc>,
    /// Until when a part that Telegram never confirmed may have arrived.
    arriving_until: Option<DateTime<Utc>>,
    pub(crate) open: bool,
    /// Whether it was open as they wrote, rather than closed just before.
    pub(crate) open_then: bool,
    /// Whether their words may still be meant for it.
    pub(crate) current: bool,
    /// Whether this chat may still answer it.
    pub(crate) for_chat: bool,
    pub(crate) answered_here: bool,
}

impl Shown {
    fn of(
        copy: &ChatCopy,
        closed_at: Option<DateTime<Utc>>,
        written: Written,
        part_takes: Duration,
    ) -> Self {
        Self {
            last_message: written.last_seen(&copy.message_ids),
            at: copy.delivered_at.unwrap_or(copy.started_at),
            arriving_until: copy
                .pending
                .as_ref()
                .map(|part| part.started_at + part_takes),
            open: closed_at.is_none(),
            open_then: closed_at.is_none_or(|at| at.timestamp() >= written.at().timestamp()),
            current: closed_at.is_none_or(|at| written.just_after(at)),
            for_chat: true,
            answered_here: false,
        }
    }

    /// Whether the chat shows it below a message sent at `at`.
    pub(crate) fn below(&self, message: Option<i64>, at: DateTime<Utc>) -> bool {
        if self.arriving_until.is_some_and(|until| until > at) {
            return true;
        }
        match (self.last_message, message) {
            (Some(own), Some(other)) => own > other,
            _ => self.at > at,
        }
    }
}

/// Every copy of an agent's question a chat had been shown when a message was
/// written. A closed one is still on show there, and so is one whose
/// conversation has been deleted.
pub(crate) async fn shown_to(
    state: &AppState,
    origin: &ChannelOrigin,
    written: Written,
) -> Result<Vec<Shown>, GatewayError> {
    let chat = address(origin);
    let seen = |copy: &ChatCopy| {
        copy.chat == chat
            && copy.begun()
            && written.may_have_seen(copy.started_at, &copy.message_ids)
    };
    let part_takes = state
        .telegram
        .as_ref()
        .and_then(|client| Duration::from_std(client.request_timeout).ok())
        .unwrap_or_default();
    let mut shown = Vec::new();
    for row in state
        .storage
        .agent_questions(Scope::Chat(chat.clone()))
        .await?
    {
        let mut for_chat = None;
        for copy in row.chats.iter().filter(|copy| seen(copy)) {
            let mut question = Shown::of(copy, row.closed_at, written, part_takes);
            question.for_chat = question.current
                && match for_chat {
                    Some(known) => known,
                    None => *for_chat.insert(entitled(state, &row, &chat).await?),
                };
            question.answered_here = row.answered_from.as_ref() == Some(&chat);
            shown.push(question);
        }
    }
    for removed in state.storage.removed_question_copies(&chat).await? {
        if seen(&removed.copy) {
            shown.push(Shown::of(
                &removed.copy,
                Some(removed.closed_at),
                written,
                part_takes,
            ));
        }
    }
    Ok(shown)
}

/// Take a reply that names a question of an agent's, by quoting it or by its
/// code. Words that name none are weighed with the requests for permission in
/// [`crate::question::chats`].
pub(crate) async fn answer(
    state: &AppState,
    origin: &ChannelOrigin,
    text: &str,
    kept: Option<&ChannelInboundMessage>,
) -> Result<Option<String>, GatewayError> {
    let text = text.trim();
    let native = kept.and_then(|m| m.reply_to_message_id);
    let reference_and_answer = code_and_answer(text);
    let named = reference_and_answer.is_some();
    if !named && native.is_none() {
        return Ok(None);
    }
    let chat = address(origin);
    let mut candidates = Vec::new();
    let rows = state
        .storage
        .agent_questions(Scope::Chat(chat.clone()))
        .await?;
    for row in &rows {
        for copy in row.chats.iter().filter(|copy| copy.chat == chat) {
            if native.is_some_and(|id| !copy.message_ids.contains(&id)) {
                continue;
            }
            if let Some((code, _)) = reference_and_answer
                && !code.eq_ignore_ascii_case(&reference(row.view.id, copy.revision))
            {
                continue;
            }
            candidates.push((row, copy));
        }
    }
    if candidates.is_empty() && !named {
        if kept.is_some_and(|message| message.reply_to_agent_question) {
            return Ok(Some("That question is no longer available. Send a new message without replying to the question to start work.".into()));
        }
        return Ok(None);
    }
    // A wait-only edit sends the same wording again. Its code can name
    // several messages, but must still identify a single question and wording.
    let Some(&(row, first_copy)) = candidates.first().filter(|(question, version)| {
        candidates.iter().all(|(other, copy)| {
            other.view.id == question.view.id && copy.revision == version.revision
        })
    }) else {
        return Ok(Some(
            "I couldn’t match that to one open question in this chat. Nothing has changed.".into(),
        ));
    };
    if !row.open() {
        return Ok(Some(
            "That question is closed. You can still send a message.".into(),
        ));
    }
    if !entitled(state, row, &chat).await? {
        return Ok(Some(
            "This question is no longer for this chat. Nothing has changed.".into(),
        ));
    }
    let had_arrived = |copy: &ChatCopy| {
        // Telegram shows the code only in the final part. A code on its
        // own can therefore confirm that part without inventing a message
        // number. A native reply must still match its own copy's receipt.
        let at = copy.delivered_at.or_else(|| {
            copy.pending
                .as_ref()
                .filter(|part| named && native.is_none() && part.last)
                .map(|part| part.started_at)
        });
        at.is_some_and(|at| {
            kept.is_none_or(|m| {
                m.received_at >= at
                    && m.sent_at
                        .is_none_or(|sent| sent.timestamp() >= at.timestamp())
                    && m.external_message_id.is_none_or(|id| {
                        // Leave room for the unnumbered final part too.
                        let last = id.saturating_sub(i64::from(copy.delivered_at.is_none()));
                        copy.message_ids.iter().all(|part| *part < last)
                    })
            })
        })
    };
    if !candidates.iter().any(|(_, copy)| had_arrived(copy)) {
        return Ok(Some(
            "I couldn’t confirm the whole question arrived. Reply directly to its last message or answer in Swage.".into(),
        ));
    }
    let revision = first_copy.revision;
    let choices = row
        .wording_at(revision)
        .is_some_and(|w| !w.suggestions.is_empty());
    let invalid = "Choose from the numbers shown or write an answer in words.";
    let words = reference_and_answer.map_or(text, |(_, answer)| answer);
    let Some(answer) = read(words, choices) else {
        return Ok(Some(invalid.into()));
    };
    let response = RespondToQuestion::Send { revision, answer };
    match state
        .storage
        .change_agent_questions(Change::Respond {
            id: row.view.id,
            response,
            source: Some(ChatAnswerSource {
                chat,
                inbox_id: kept.map(|m| m.id),
            }),
        })
        .await?
    {
        Ok(rows) => {
            for row in rows {
                super::publish(state, &row).await?;
            }
            Ok(Some("Answer recorded.".into()))
        }
        Err(swage_storage::agent_questions::Refused::Invalid) => Ok(Some(invalid.into())),
        Err(_) => Ok(Some(
            "That question is closed. You can still send a message.".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::code_and_answer;

    #[test]
    fn an_answer_keeps_every_mark_that_is_not_the_one_after_the_code() {
        for (written, answer) in [
            ("#q12345678-1 Bath", "Bath"),
            ("#q12345678-1: Bath, please!", "Bath, please!"),
            ("#q12345678-1. Bath", "Bath"),
            ("(#q12345678-1) Bath", "Bath"),
            ("“#q12345678-1”：Bath", "Bath"),
            ("#q12345678-1 — Bath", "Bath"),
            ("#q12345678-1:5", "5"),
            ("#q12345678-1:.5", ".5"),
            ("#q12345678-1.5", ".5"),
            ("#q12345678-1:../reports", "../reports"),
            ("#q12345678-1../reports", "../reports"),
            ("#q12345678-1: ...or York", "...or York"),
            ("#q12345678-1 -5", "-5"),
            ("#q12345678-1:-5", "-5"),
            ("#q12345678-1 `Bath`", "`Bath`"),
            ("#q12345678-1:'Bath'", "'Bath'"),
            ("#q12345678-1:\n- Bath\n- York", "- Bath\n- York"),
            ("#q12345678-1\n- Bath\n- York", "- Bath\n- York"),
            ("#q12345678-1", ""),
            ("#q12345678-1:", ""),
            ("#q12345678-1...", ""),
        ] {
            let read = code_and_answer(written).map(|(_, answer)| answer);
            assert_eq!(read, Some(answer), "{written}");
        }
        assert!(code_and_answer("#q12345678-1st draft").is_none());
        assert!(code_and_answer("#quarter-end prepare the report").is_none());
    }
}
