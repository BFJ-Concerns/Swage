//! Linked chats keep the wording and message identity of each delivered
//! copy. A reference to a question about the work never selects a grant.

use crate::{
    channel_gateway::{
        ChannelOrigin, DeliveryAttribution, QuestionChatDelivery, deliver_question_to_chat,
        origin_of_link,
    },
    question::in_words,
    resumption::schedule_routing_of_turn,
    schedule,
    state::AppState,
};
use chrono::Utc;
use swage_core::GatewayError;
use swage_protocol::client::agent_question::{AgentQuestion, PersonAnswer, RespondToQuestion};
use swage_storage::{
    PendingChannelOrigin,
    agent_questions::{Change, ChatCopy, Scope},
    model::ChannelInboundMessage,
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
    let code = reference(view.id, view.revision);
    lines.push(format!(
        "Reply to this message or start with {code} followed by {what}. Write “you decide” to leave it to the agent."
    ));
    lines.join("\n")
}

pub(super) fn tell_of(state: &AppState, view: &AgentQuestion) {
    let state = state.clone();
    let view = view.clone();
    tokio::spawn(async move {
        if let Err(error) = tell(&state, &view).await {
            tracing::warn!(%error, question = %view.id, "could not send question to linked chats");
        }
    });
}

/// A scheduled turn can ask outside its own conversation, but only in a
/// linked chat the run began for and the schedule still names. A withdrawn
/// destination must not turn into permission to use the conversation's chats.
async fn chats_for(
    state: &AppState,
    view: &AgentQuestion,
) -> Result<Vec<ChannelOrigin>, GatewayError> {
    let links = state.storage.list_channel_links().await?;
    if links.is_empty() {
        return Ok(Vec::new());
    }
    let runs = schedule_routing_of_turn(state, view.turn_id).await?;
    if runs.is_empty() {
        return links
            .into_iter()
            .filter(|link| link.session_id == Some(view.session_id))
            .map(|link| origin_of_link(&link))
            .collect();
    }
    let mut targets = Vec::new();
    for run in runs {
        if let Some(routing) = run.delivery_routing {
            let live = schedule::output_targets(state, run.schedule_id).await?;
            targets.extend(
                schedule::routing_targets(&routing)?
                    .into_iter()
                    .filter(|target| live.contains(target)),
            );
        }
    }
    let mut chats = Vec::new();
    for link in links {
        let chat = origin_of_link(&link)?;
        if targets.contains(&chat.home_target()) {
            chats.push(chat);
        }
    }
    Ok(chats)
}

fn address(origin: &ChannelOrigin) -> PendingChannelOrigin {
    PendingChannelOrigin {
        integration: origin.integration.as_metadata_value().into(),
        account: origin.account.clone(),
        conversation: origin.conversation.clone(),
    }
}

async fn tell(state: &AppState, view: &AgentQuestion) -> Result<(), GatewayError> {
    for chat in chats_for(state, view).await? {
        let target = chat.home_target();
        let mut copy = ChatCopy {
            chat: address(&chat),
            revision: view.revision,
            delivered_at: None,
            message_ids: Vec::new(),
        };
        // A bare yes during the send is already ambiguous.
        if state
            .storage
            .change_agent_questions(Change::Chat {
                id: view.id,
                copy: copy.clone(),
            })
            .await?
            .is_err()
        {
            return Ok(());
        }
        let attribution = DeliveryAttribution {
            turn_id: Some(view.turn_id),
            ..Default::default()
        };
        match deliver_question_to_chat(
            state,
            view.session_id,
            attribution,
            &target,
            &message(view),
            None,
        )
        .await
        {
            QuestionChatDelivery::Delivered {
                external_message_ids,
            } => {
                copy.delivered_at = Some(Utc::now());
                copy.message_ids = external_message_ids;
                let _still_open = state
                    .storage
                    .change_agent_questions(Change::Chat { id: view.id, copy })
                    .await?;
            }
            QuestionChatDelivery::Failed(error) => {
                tracing::warn!(%error, question = %view.id, "question delivery failed")
            }
            QuestionChatDelivery::Uncertain => {
                tracing::warn!(question = %view.id, "question delivery uncertain")
            }
        }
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

pub(crate) async fn answer(
    state: &AppState,
    origin: &ChannelOrigin,
    text: &str,
    kept: Option<&ChannelInboundMessage>,
) -> Result<Option<String>, GatewayError> {
    let text = text.trim();
    let native = kept.and_then(|m| m.reply_to_message_id);
    let (first, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let named = first.to_ascii_lowercase().starts_with("#q") && first.contains('-');
    let bare = in_words::read(text).is_some_and(|said| said.is_bare());
    if !named && native.is_none() && !bare {
        return Ok(None);
    }
    let chat = address(origin);
    let mut candidates = Vec::new();
    let rows = state.storage.agent_questions(Scope::Open).await?;
    for row in &rows {
        for copy in row.chats.iter().filter(|copy| copy.chat == chat) {
            if native.is_some_and(|id| !copy.message_ids.contains(&id)) {
                continue;
            }
            if named && !first.eq_ignore_ascii_case(&reference(row.view.id, copy.revision)) {
                continue;
            }
            candidates.push((row, copy));
        }
    }
    if candidates.is_empty() && !named {
        return Ok(None);
    }
    if !named && native.is_none() {
        return Ok(Some("Reply to the agent’s question directly or put its #q code first. For permission use “allow” or “don’t allow”.".into()));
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
    if !chats_for(state, &row.view).await?.contains(origin) {
        return Ok(Some(
            "This question is no longer for this chat. Nothing has changed.".into(),
        ));
    }
    let had_arrived = |copy: &ChatCopy| {
        copy.delivered_at.is_some_and(|at| {
            kept.is_none_or(|m| {
                m.received_at >= at
                    && m.sent_at
                        .is_none_or(|sent| sent.timestamp() >= at.timestamp())
                    && m.external_message_id
                        .is_none_or(|id| copy.message_ids.iter().all(|part| *part < id))
            })
        })
    };
    if !candidates.iter().any(|(_, copy)| had_arrived(copy)) {
        return Ok(Some(
            "The full question hadn’t arrived yet. Please answer it again.".into(),
        ));
    }
    let revision = first_copy.revision;
    let choices = row
        .wording_at(revision)
        .is_some_and(|w| !w.suggestions.is_empty());
    let invalid = "Choose from the numbers shown or write an answer in words.";
    let Some(answer) = read(if named { rest.trim() } else { text }, choices) else {
        return Ok(Some(invalid.into()));
    };
    let response = RespondToQuestion::Send { revision, answer };
    match state
        .storage
        .change_agent_questions(Change::Respond {
            id: row.view.id,
            response,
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
