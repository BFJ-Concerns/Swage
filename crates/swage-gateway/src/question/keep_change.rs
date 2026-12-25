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
//! undone when it starts again (`super::deadline::restore_timers`).
//!
//! Another way the person comes to be cut off, such as a linked chat an agent
//! could take away, is a [`Changed`] variant with an arm in [`put_back`].

use chrono::Duration;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use swage_core::GatewayError;
use swage_protocol::client::question::{QuestionOwner, QuestionPlace, QuestionSubject};
use swage_storage::model::{SessionQuestionDecision, SessionQuestionResult};
use swage_storage::{ApprovalRequest, MessageOrigin, NewApprovalRequest};
use uuid::Uuid;

use super::{question_place, waiting, wording};
use crate::config_change::{ConfigChangeCaller, RouteCaller};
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
    /// The model a conversation runs on, by its catalogue key.
    ConversationModel {
        session_id: Uuid,
        before: String,
        after: String,
    },
}

/// The settings [`ways_in`] reads, by the way in they are together. Each way
/// goes back by itself, and whole: a person who has changed part of one since
/// has it as they want it.
const WAYS: [&[&str]; 2] = [
    &[
        "default_model",
        "default_model_automatic",
        "default_provider",
    ],
    &["voice"],
];

/// The settings the person reaches Swage through, as they stand.
pub(crate) fn ways_in(state: &AppState) -> Map<String, Value> {
    let config = state.active_config();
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

/// What differs between two readings of [`ways_in`], where a person would
/// notice.
pub(crate) fn settings_changed(
    before: &Map<String, Value>,
    after: &Map<String, Value>,
) -> Option<Changed> {
    let (mut was, mut is) = differing(before, after);
    if !was.contains_key("default_model") {
        // Whose choice the model is, and the provider a model named without
        // one is looked for at, change nothing about what answers.
        for beside in ["default_model_automatic", "default_provider"] {
            was.remove(beside);
            is.remove(beside);
        }
    }
    (!was.is_empty()).then_some(Changed::Settings {
        before: was,
        after: is,
    })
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

/// Ask the person whether to keep `changed`, which `caller` has just made.
/// Nothing is asked of a change the person made themselves, nor where every
/// question is skipped.
pub(crate) async fn ask(
    state: &AppState,
    caller: &RouteCaller,
    changed: Changed,
) -> Result<(), GatewayError> {
    let Some(agent) = caller.agent() else {
        return Ok(());
    };
    if state.active_config().dangerously_skip_permissions {
        return Ok(());
    }
    let conversation = waiting::conversation_of(state, agent.session_id).await?;
    if let Changed::ConversationModel { session_id, .. } = &changed
        && *session_id != conversation
        && !super::chats::talks_to(state, *session_id).await?
    {
        // Another conversation, and the person still has this one.
        return Ok(());
    }
    let Some(changed) = taking_over(state, changed).await? else {
        return Ok(());
    };
    let subject = QuestionSubject::KeepChange {
        change: wording::change_words(&changed),
    };
    let place = QuestionPlace {
        turn_id: agent.turn_id,
        ..question_place(state, conversation).await?
    };
    let question = state
        .storage
        .create_approval(NewApprovalRequest {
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
        .await?;
    waiting::put(state, &question).await;
    Ok(())
}

/// Ask whether to keep what an agent's change of settings made of the ways
/// the person reaches Swage, which were `before`.
pub(crate) async fn ask_after_settings(
    state: &AppState,
    caller: &RouteCaller,
    before: &Map<String, Value>,
) -> Result<(), GatewayError> {
    match settings_changed(before, &ways_in(state)) {
        Some(changed) => ask(state, caller, changed).await,
        None => Ok(()),
    }
}

/// `changed`, going back past an earlier change of the same thing that the
/// person has not answered for. The earlier question is closed: there is one
/// thing to keep or not, and none where this change undid the earlier one.
async fn taking_over(state: &AppState, changed: Changed) -> Result<Option<Changed>, GatewayError> {
    let mut changed = changed;
    for question in state.storage.list_all_pending().await? {
        let (QuestionOwner::Session(session_id), Some(earlier)) =
            (question.owner, changed_by(&question))
        else {
            continue;
        };
        if !changed.is_of_the_same_as(&earlier) {
            continue;
        }
        let closed = state
            .storage
            .decide_session_question(
                session_id,
                question.id,
                SessionQuestionDecision::Reject {
                    reason: Some("changed again before an answer".to_owned()),
                },
            )
            .await?;
        // Answered since it was read here. What was kept is what this change
        // goes back to.
        if matches!(closed, SessionQuestionResult::Closed) {
            continue;
        }
        // This change takes its place, so nothing of it is left to undo.
        state.storage.followed_up(question.id).await?;
        super::deadline::announce_closed(state, session_id, &question).await;
        let Some(both) = changed.since(earlier, &ways_in(state)) else {
            return Ok(None);
        };
        changed = both;
    }
    Ok(Some(changed))
}

impl Changed {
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
    fn since(self, earlier: Self, now: &Map<String, Value>) -> Option<Self> {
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
                take(&mut was, stood);
                settings_changed(&was, now)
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
                let before = if before == made { first } else { before };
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

/// The values of `before` a change to `after` can still go back to: those of
/// each way in that `now` has as the change made it.
fn still_there(
    before: &Map<String, Value>,
    after: &Map<String, Value>,
    now: &Map<String, Value>,
) -> Map<String, Value> {
    WAYS.iter()
        .filter(|way| {
            way.iter().all(|name| {
                after
                    .get(*name)
                    .is_none_or(|made| holds(now.get(*name).unwrap_or(&Value::Null), made))
            })
        })
        .flat_map(|way| way.iter())
        .filter_map(|name| Some(((*name).to_owned(), before.get(*name)?.clone())))
        .collect()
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
/// keep it, and tell them how that went.
pub(crate) async fn undo(state: &AppState, question: &ApprovalRequest) {
    let (Some(changed), Some(session_id)) = (changed_by(question), question.session_id) else {
        return;
    };
    let said = match put_back(state, &changed).await {
        Ok(Some(undone)) => wording::undone(&undone),
        // Somebody has changed it since, and theirs stands.
        Ok(None) => return,
        Err(error) => {
            tracing::error!(approval_id = %question.id, %error, "a change nobody said to keep could not be undone");
            wording::not_undone(&changed, &error.to_string())
        }
    };
    if let Err(error) = tell(state, session_id, question, said).await {
        tracing::warn!(%session_id, %error, "could not say in the conversation that a change was undone");
    }
}

/// Put back what was there before, but for what is no longer as the change
/// made it. Returns what was put back.
async fn put_back(state: &AppState, changed: &Changed) -> Result<Option<Changed>, ApiError> {
    match changed {
        Changed::Settings { before, after } => {
            let before = still_there(before, after, &ways_in(state));
            if before.is_empty() {
                return Ok(None);
            }
            let mut change = before.clone();
            if change.get("default_model_automatic") != Some(&json!(true)) {
                // The person's own choice, which its provider follows.
                change.remove("default_model_automatic");
                change.remove("default_provider");
            }
            crate::settings::apply_settings_change(
                state,
                ConfigChangeCaller::NOT_KEPT,
                crate::settings::ChangeMadeBy::Person,
                change,
            )
            .await?;
            Ok(Some(Changed::Settings {
                before,
                after: after.clone(),
            }))
        }
        Changed::ConversationModel {
            session_id,
            before,
            after,
        } => {
            let now = state
                .storage
                .get_session(*session_id)
                .await
                .map_err(|error| ApiError::internal(error.to_string()))?
                .and_then(|session| session.selected_model_id);
            if now.as_ref() != Some(after) {
                return Ok(None);
            }
            crate::conversation_model::select(
                state,
                *session_id,
                before,
                ConfigChangeCaller::NOT_KEPT,
            )
            .await?;
            Ok(Some(changed.clone()))
        }
    }
}

/// Whether `whole` has every value `part` does.
fn holds(whole: &Value, part: &Value) -> bool {
    match (whole, part) {
        (Value::Object(whole), Value::Object(part)) => part
            .iter()
            .all(|(name, value)| holds(whole.get(name).unwrap_or(&Value::Null), value)),
        _ => whole == part,
    }
}

async fn tell(
    state: &AppState,
    session_id: Uuid,
    question: &ApprovalRequest,
    content: String,
) -> Result<(), GatewayError> {
    let thread = waiting::thread_of(state, session_id, question).await?;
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
