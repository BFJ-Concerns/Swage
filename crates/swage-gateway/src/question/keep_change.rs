//! A change to the way the person reaches Swage, kept only if they say so.
//!
//! An agent may change which model answers and which voice speaks, and either
//! can leave the person with nothing they can use: a model whose provider
//! refuses it, a voice that says nothing. Somebody who has no other way to a
//! computer cannot then put it back. So such a change takes effect, and the
//! person is asked whether to keep it ([`ask`]). Where they say no, or say
//! nothing for [`KEPT_FOR`], it is undone ([`undo`]) and they are told.
//!
//! What was changed, from what and to what, is kept on the question itself
//! ([`Changed`]), so a change left unanswered as the gateway stopped is still
//! undone when it starts again (`super::deadline::restore_timers`). A change
//! never stands with nobody asked: one whose question cannot be put is undone
//! there and then, and one whose conversation is deleted before anybody
//! answered goes back with it ([`undo_unanswered_in`]).
//!
//! Each value goes back only where it is still what the agent made it, so
//! what the person has chosen since stands and the rest still goes back.
//!
//! The person is asked in the conversation the agent works in or, where it
//! changed the model of a linked chat, in that chat. Another conversation is
//! not asked about: the person still has the one they are in.
//!
//! Another way the person comes to be cut off, such as a linked chat an agent
//! could take away, is a [`Changed`] variant with an arm in [`put_back`].

use chrono::Duration;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use swage_core::GatewayError;
use swage_protocol::client::question::{QuestionOwner, QuestionSubject};
use swage_storage::{ApprovalRequest, ApprovalState, MessageOrigin, NewApprovalRequest};
use uuid::Uuid;

use super::{turn_question_place, waiting, wording};
use crate::config_change::{AgentCaller, ConfigChangeCaller};
use crate::conversation_model::Answering;
use crate::error::ApiError;
use crate::state::AppState;

/// How long the person has to say that a change stays.
pub(crate) const KEPT_FOR: Duration = Duration::minutes(10);

/// The key of the question's context that holds what was changed.
const CONTEXT_KEY: &str = "changed";

/// What an agent changed, with what it was before.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "what", rename_all = "snake_case")]
pub(crate) enum Changed {
    /// Settings of the install the person reaches Swage through, by section
    /// and name as the Settings document has them, each one that differs.
    Settings {
        before: Map<String, Value>,
        after: Map<String, Value>,
    },
    /// What answers in a conversation.
    ConversationModel {
        session_id: Uuid,
        before: Answering,
        after: Answering,
    },
}

/// The settings that say which model answers. They are one choice, and go back
/// together; every other value goes back by itself.
const THE_DEFAULT_MODEL: [&str; 3] = [
    "default_model",
    "default_model_automatic",
    "default_provider",
];

/// The settings the person reaches Swage through, as they stand.
fn ways_in(config: &swage_config::ResolvedConfig) -> Map<String, Value> {
    let mut ways = Map::new();
    ways.insert("default_model".into(), json!(config.models.default));
    ways.insert(
        "default_model_automatic".into(),
        json!(config.models.default_is_automatic()),
    );
    ways.insert("default_provider".into(), json!(config.providers.default));
    if let Ok(voice) = serde_json::to_value(&config.runtime.voice) {
        ways.insert("voice".into(), voice);
    }
    ways
}

/// What differs between two readings of [`ways_in`].
fn settings_changed(before: &Map<String, Value>, after: &Map<String, Value>) -> Option<Changed> {
    let (before, after) = differing(before, after);
    (!before.is_empty()).then_some(Changed::Settings { before, after })
}

fn differing(
    before: &Map<String, Value>,
    after: &Map<String, Value>,
) -> (Map<String, Value>, Map<String, Value>) {
    let (mut was, mut is) = (Map::new(), Map::new());
    let names: std::collections::BTreeSet<_> = before.keys().chain(after.keys()).collect();
    for name in names {
        let (old, new) = (
            before.get(name).unwrap_or(&Value::Null),
            after.get(name).unwrap_or(&Value::Null),
        );
        if old == new {
            continue;
        }
        let (old, new) = match (old, new) {
            (Value::Object(old), Value::Object(new)) => {
                let (old, new) = differing(old, new);
                (Value::Object(old), Value::Object(new))
            }
            _ => (old.clone(), new.clone()),
        };
        was.insert(name.clone(), old);
        is.insert(name.clone(), new);
    }
    (was, is)
}

/// Keep the writer lock until the question is on record. Release it
/// before telling linked chats or making another save to undo this one.
/// Boxed because putting settings back goes through the same save.
pub(crate) fn ask<'a>(
    state: &'a AppState,
    agent: &'a AgentCaller,
    changed: Changed,
    writer: tokio::sync::OwnedMutexGuard<()>,
) -> futures::future::BoxFuture<'a, Result<(), GatewayError>> {
    Box::pin(async move {
        let Err(error) = put_question(state, agent, &changed, writer).await else {
            return Ok(());
        };
        let why = match put_back(state, &changed).await {
            Ok(_) => "so the change was undone".to_owned(),
            Err(stays) => format!("and the change could not be undone: {stays}"),
        };
        Err(GatewayError::RuntimeError(format!(
            "The person could not be asked whether to keep this ({error}), {why}"
        )))
    })
}

/// Ask about `changed`, taking the place of every question still open about
/// the same thing: there is one thing to keep or not, and none where this
/// change undid the earlier ones.
async fn put_question(
    state: &AppState,
    agent: &AgentCaller,
    changed: &Changed,
    writer: tokio::sync::OwnedMutexGuard<()>,
) -> Result<(), GatewayError> {
    let mut conversation = crate::resumption::conversation_of(state, agent.session_id).await?;
    let mut turn_id = agent.turn_id;
    if let Changed::ConversationModel { session_id, .. } = changed
        && *session_id != conversation
    {
        if !super::chats::talks_to(state, *session_id).await? {
            // Another conversation, and the person still has this one.
            return Ok(());
        }
        (conversation, turn_id) = (*session_id, None);
    }
    if super::switched_off_in(state, conversation).await? {
        return Ok(());
    }
    loop {
        let mut earlier = Vec::new();
        let mut whole = Some(changed.clone());
        let mut combined = false;
        for (asked_in, question, before_it) in changes_not_kept(state).await? {
            if changed.is_of_the_same_as(&before_it) {
                combined = true;
                whole = whole.and_then(|whole| {
                    whole.since(before_it, &ways_in(&state.active_config()), &question.state)
                });
                // A refusal has its own undo waiting for the writer lock.
                // Only an open question needs replacing.
                if question.state == ApprovalState::Pending {
                    earlier.push((asked_in, question));
                }
            }
        }
        // An answer given since they were read leaves nothing replaced, and
        // what it kept is then what this change goes back to.
        let replaced: Vec<_> = earlier
            .iter()
            .map(|(asked_in, question)| (*asked_in, question.id))
            .collect();
        match whole {
            Some(whole) if whole.shows() => {
                let question = question_about(state, agent, conversation, turn_id, whole).await?;
                let Some(question) = state
                    .storage
                    .replace_session_questions(replaced, CHANGED_AGAIN, question)
                    .await?
                else {
                    continue;
                };
                drop(writer);
                close_on_every_view(state, &earlier).await;
                waiting::put(state, &question).await;
            }
            whole => {
                for (asked_in, id) in replaced {
                    state
                        .storage
                        .withdraw_session_question(asked_in, id, CHANGED_AGAIN)
                        .await?;
                }
                drop(writer);
                close_on_every_view(state, &earlier).await;
                // The same model answers as before the agent changed it, and
                // is chosen as it was, with the effort it had.
                if let Some(whole) = whole.filter(|_| combined) {
                    put_back(state, &whole)
                        .await
                        .map_err(|error| GatewayError::RuntimeError(error.to_string()))?;
                }
            }
        }
        return Ok(());
    }
}

/// Why a question about a change ended without an answer.
const CHANGED_AGAIN: &str = "changed again before an answer";

async fn close_on_every_view(state: &AppState, closed: &[(Uuid, ApprovalRequest)]) {
    for (asked_in, question) in closed {
        super::deadline::announce_closed(state, *asked_in, question).await;
    }
}

async fn question_about(
    state: &AppState,
    agent: &AgentCaller,
    conversation: Uuid,
    turn_id: Option<Uuid>,
    changed: Changed,
) -> Result<NewApprovalRequest, GatewayError> {
    let subject = QuestionSubject::KeepChange {
        change: wording::change_words(&changed),
    };
    let place = turn_question_place(state, conversation, turn_id).await?;
    Ok(NewApprovalRequest {
        owner: QuestionOwner::Session(conversation),
        agent_id: agent.agent_id.to_string(),
        offered: subject.offered_scopes(&place),
        prompt: wording::keep_change(&changed, KEPT_FOR.num_minutes()),
        subject,
        tool_name: None,
        tool_arguments: None,
        hook_name: None,
        context: Some(json!({ CONTEXT_KEY: changed })),
        timeout_at: Some(chrono::Utc::now() + KEPT_FOR),
        timeout_policy: Default::default(),
        place: Some(place),
    })
}

/// Compare only the two configurations belonging to this save.
pub(crate) fn settings_change(
    before: &swage_config::ResolvedConfig,
    after: &swage_config::ResolvedConfig,
) -> Option<Changed> {
    settings_changed(&ways_in(before), &ways_in(after))
}

impl Changed {
    /// Whether a person would notice. Whose choice the default model is, and
    /// the provider a model named without one is looked for at, change nothing
    /// about what answers.
    fn shows(&self) -> bool {
        match self {
            Self::Settings { before, .. } => before
                .keys()
                .any(|name| name == "default_model" || !THE_DEFAULT_MODEL.contains(&name.as_str())),
            Self::ConversationModel { before, after, .. } => before.model != after.model,
        }
    }

    fn is_of_the_same_as(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Settings { before, .. }, Self::Settings { before: other, .. }) => {
                other.keys().any(|name| before.contains_key(name))
            }
            (
                Self::ConversationModel { session_id, .. },
                Self::ConversationModel {
                    session_id: other, ..
                },
            ) => session_id == other,
            _ => false,
        }
    }

    /// This change, just made, and `earlier` as one, or none where the two
    /// together changed nothing. `now` is [`ways_in`] with both made. What
    /// was changed between them was the person's own choice, and this change
    /// goes back to that.
    fn since(
        self,
        earlier: Self,
        now: &Map<String, Value>,
        decision: &ApprovalState,
    ) -> Option<Self> {
        match (self, earlier) {
            (
                Self::Settings { before, .. },
                Self::Settings {
                    before: first,
                    after: made,
                },
            ) => {
                let mut was = now.clone();
                take(&mut was, before);
                let stood = still_there(&first, &made, &was);
                // A refused change still goes back wherever this save left
                // it alone. Leave those values out of the new question.
                // For instance, changing the model again must not offer to
                // keep a voice the person has already refused.
                let mut stays = now.clone();
                if *decision != ApprovalState::Pending {
                    take(&mut stays, still_there(&stood, &made, now));
                }
                take(&mut was, stood);
                settings_changed(&was, &stays)
            }
            (
                Self::ConversationModel {
                    session_id,
                    before,
                    after,
                },
                Self::ConversationModel {
                    before: first,
                    after: made,
                    ..
                },
            ) => {
                let before = if before.model == made.model {
                    Answering {
                        effort: if before.effort == made.effort {
                            first.effort
                        } else {
                            before.effort
                        },
                        ..first
                    }
                } else {
                    before
                };
                (before != after).then_some(Self::ConversationModel {
                    session_id,
                    before,
                    after,
                })
            }
            (changed, _) => Some(changed),
        }
    }
}

/// The values of `before` a change to `after` can still go back to: those
/// that `now` has as the change made them.
fn still_there(
    before: &Map<String, Value>,
    after: &Map<String, Value>,
    now: &Map<String, Value>,
) -> Map<String, Value> {
    let value = |of: &Map<String, Value>, name: &str| of.get(name).cloned().unwrap_or_default();
    let model_stands = THE_DEFAULT_MODEL
        .iter()
        .all(|name| !after.contains_key(*name) || value(after, name) == value(now, name));
    before
        .iter()
        .filter_map(|(name, was)| {
            let goes_back = if THE_DEFAULT_MODEL.contains(&name.as_str()) {
                model_stands.then(|| was.clone())
            } else {
                as_it_was(was, &value(after, name), &value(now, name))
            };
            Some((name.clone(), goes_back?))
        })
        .collect()
}

/// The part of `was` that `now` still has as it was `made`, or none.
fn as_it_was(was: &Value, made: &Value, now: &Value) -> Option<Value> {
    let (Value::Object(was), Value::Object(made), Value::Object(now)) = (was, made, now) else {
        return (made == now).then(|| was.clone());
    };
    let value = |of: &Map<String, Value>, name: &str| of.get(name).cloned().unwrap_or_default();
    let parts: Map<String, Value> = was
        .iter()
        .filter_map(|(name, was)| {
            let goes_back = as_it_was(was, &value(made, name), &value(now, name))?;
            Some((name.clone(), goes_back))
        })
        .collect();
    (!parts.is_empty()).then_some(Value::Object(parts))
}

/// Give `values` every value of `others`, a value of null included.
fn take(values: &mut Map<String, Value>, others: Map<String, Value>) {
    for (name, other) in others {
        match (values.get_mut(&name), other) {
            (Some(Value::Object(values)), Value::Object(others)) => take(values, others),
            (_, other) => {
                values.insert(name, other);
            }
        }
    }
}

/// What the change `question` asks about was.
fn changed_by(question: &ApprovalRequest) -> Option<Changed> {
    if !matches!(question.subject, QuestionSubject::KeepChange { .. }) {
        return None;
    }
    serde_json::from_value(question.context.as_ref()?.get(CONTEXT_KEY)?.clone()).ok()
}

/// Undo the change `question` asked about, since the person did not say to
/// keep it, and tell them. Returns whether anything went back; `false` means
/// the person's later choice stayed in place.
pub(crate) async fn undo(
    state: &AppState,
    question: &ApprovalRequest,
) -> Result<bool, GatewayError> {
    let Some(changed) = changed_by(question) else {
        return Ok(false);
    };
    let undone = put_back(state, &changed)
        .await
        .map_err(|error| GatewayError::RuntimeError(error.to_string()))?;
    // Where somebody has changed it since, theirs stands.
    if let Some(undone) = undone {
        tell(state, question, wording::undone(&undone)).await;
        return Ok(true);
    }
    Ok(false)
}

/// Give up undoing the change that question `id` asked about, where it did
/// ask about one, and tell the person that it stays and why.
pub(crate) async fn could_not_undo(
    state: &AppState,
    id: Uuid,
    why: &GatewayError,
) -> Result<(), GatewayError> {
    let Some(question) = state.storage.get_approval(id).await? else {
        return Ok(());
    };
    if let Some(changed) = changed_by(&question)
        && state
            .storage
            .followed_up(id, question.state.clone())
            .await?
    {
        tell(
            state,
            &question,
            wording::not_undone(&changed, &why.to_string()),
        )
        .await;
    }
    Ok(())
}

/// Read open questions first so a refusal during the read cannot go
/// missing. Prefer the decision where a question was seen twice.
/// Work backwards from the latest change to the original.
async fn changes_not_kept(
    state: &AppState,
) -> Result<Vec<(Uuid, ApprovalRequest, Changed)>, GatewayError> {
    let pending = state.storage.list_all_pending().await?;
    let mut asked = state.storage.questions_to_follow_up().await?;
    asked.extend(pending);
    asked.sort_by_key(|q| std::cmp::Reverse((q.created_at, q.id)));
    asked.dedup_by_key(|q| q.id);
    Ok(asked
        .into_iter()
        .filter_map(|question| {
            let QuestionOwner::Session(session) = question.owner else {
                return None;
            };
            if question.state == ApprovalState::Approved {
                return None;
            }
            let changed = changed_by(&question)?;
            Some((session, question, changed))
        })
        .collect())
}

/// Undo every change nobody has said to keep in `sessions`, which are about
/// to be deleted with their questions.
pub(crate) async fn undo_unanswered_in(
    state: &AppState,
    sessions: &[Uuid],
) -> Result<(), GatewayError> {
    for (asked_in, question, changed) in changes_not_kept(state).await? {
        // The model of a conversation that is going goes with it.
        let goes_with_it = matches!(
            &changed,
            Changed::ConversationModel { session_id, .. } if sessions.contains(session_id)
        );
        if !sessions.contains(&asked_in) || goes_with_it {
            continue;
        }
        put_back(state, &changed)
            .await
            .map_err(|error| GatewayError::RuntimeError(error.to_string()))?;
        state
            .storage
            .withdraw_session_question(asked_in, question.id, "its conversation is deleted")
            .await?;
    }
    Ok(())
}

/// Put back what was there before, but for what is no longer as the change
/// made it. Returns what was put back.
async fn put_back(state: &AppState, changed: &Changed) -> Result<Option<Changed>, ApiError> {
    match changed {
        Changed::Settings { before, after } => {
            let mut back = Map::new();
            crate::settings::put_settings_back(state, ConfigChangeCaller::NOT_KEPT, || {
                back = still_there(before, after, &ways_in(&state.active_config()));
                let mut change = back.clone();
                if change.get("default_model_automatic") != Some(&json!(true)) {
                    // The person's own choice, which its provider follows.
                    change.remove("default_model_automatic");
                    if change.contains_key("default_model") {
                        change.remove("default_provider");
                    }
                }
                change
            })
            .await?;
            Ok((!back.is_empty()).then(|| Changed::Settings {
                before: back,
                after: after.clone(),
            }))
        }
        Changed::ConversationModel {
            session_id,
            before,
            after,
        } => {
            let session = state.storage.get_session(*session_id).await;
            if session
                .map_err(|error| ApiError::internal(error.to_string()))?
                .is_none()
            {
                return Ok(None);
            }
            let back = crate::conversation_model::put_back(
                state,
                *session_id,
                before,
                after,
                ConfigChangeCaller::NOT_KEPT,
            )
            .await?;
            Ok(back.map(|before| Changed::ConversationModel {
                session_id: *session_id,
                before,
                after: after.clone(),
            }))
        }
    }
}

/// Say `content` where `question` was asked. That the change was undone holds
/// whether or not anybody hears it.
async fn tell(state: &AppState, question: &ApprovalRequest, content: String) {
    let Some(session_id) = question.session_id else {
        return;
    };
    if let Err(error) = say(state, session_id, question, content).await {
        tracing::warn!(%session_id, %error, "could not say in the conversation what became of a change");
    }
}

async fn say(
    state: &AppState,
    session_id: Uuid,
    question: &ApprovalRequest,
    content: String,
) -> Result<(), GatewayError> {
    let thread =
        crate::resumption::thread_of(state, session_id, waiting::asked_in(question)).await?;
    super::chats::say(state, session_id, &content).await;
    crate::service::append_platform_message(
        state,
        crate::service::PlatformMessage {
            session_id,
            thread_id: thread.id,
            turn_id: None,
            agent_id: question.agent_id.clone(),
            origin: MessageOrigin::Platform,
            content,
        },
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
