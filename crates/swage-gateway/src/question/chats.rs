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

/// The question as a chat shows it, with the words that answer it.
fn as_text(question: &ApprovalRequest) -> String {
    if !question.subject.allowed_by_word() {
        return format!(
            "{}\n\nAnswer this one in Swage, or reply “not now”.",
            question.prompt
        );
    }
    if matches!(question.subject, QuestionSubject::KeepChange { .. }) {
        return format!("{}\n\nReply “keep it” or “put it back”.", question.prompt);
    }
    let mut text = format!("{}\n\nReply “allow” or “don’t allow”.", question.prompt);
    if question.offered.len() > 1 {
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
    let plain = format!("“Allow” is {}.", lasts(*plain, &question.subject));
    if others.is_empty() {
        return plain;
    }
    let others: Vec<_> = others
        .iter()
        .map(|scope| format!("“allow {}”", said_for(*scope)))
        .collect();
    format!("{plain} You can also say {}.", others.join(", "))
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

/// Read a chat's message, which would go to `session_id`, as the answer to a
/// question put in that chat. The conversation's own questions come before
/// those of work that is nobody's conversation, and a bare "yes" answers none
/// of either while the conversation's agent waits for one itself.
pub(crate) async fn answer(
    state: &AppState,
    chat: &ChannelOrigin,
    session_id: Uuid,
    message: &str,
) -> Result<Option<Answer>, GatewayError> {
    let Some(said) = in_words::read(message) else {
        return Ok(None);
    };
    let open = in_words::open_in(state, session_id).await?;
    if let Some(answer) = in_words::answer_to(state, said, session_id, None, open).await? {
        return Ok(Some(answer));
    }
    let mut elsewhere = Vec::new();
    for question in state.storage.list_approvals().await? {
        if matches!(
            question.state,
            ApprovalState::Pending | ApprovalState::Expired
        ) && question.session_id != Some(session_id)
            && matches!(question.owner, QuestionOwner::Session(_))
            && chats_for(state, &question).await?.contains(chat)
        {
            elsewhere.push(question);
        }
    }
    let elsewhere = in_words::before_the_person(state, elsewhere).await?;
    in_words::answer_to(state, said, session_id, None, elsewhere).await
}

/// Say in the chat how its answer was taken.
pub(crate) fn taken(answered: &Answered) -> String {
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
        format!("Allowed, {lasts}.")
    } else {
        "Not allowed. Nothing was done.".to_owned()
    };
    format!("{what}\n\n{}", answered.question.prompt)
}

#[cfg(test)]
mod tests;
