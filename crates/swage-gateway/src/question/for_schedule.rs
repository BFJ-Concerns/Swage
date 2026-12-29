//! What the runs of a schedule are allowed.
//!
//! A schedule is asked about once, as it is made ([`ask`]): the agent that
//! makes it names what its runs will use, and what of that waits for a yes is
//! put to the person as one question. The yes is remembered for the schedule
//! (`RememberedFor::Schedule`), so it belongs to the schedule and not to the
//! words it was made with: a schedule whose instructions or script change
//! keeps it, and the person is told so ([`say_kept`]). A run that comes upon something
//! nobody named asks for it then, and that answer is the schedule's too
//! (`super::waiting::leave`).

use serde_json::Value;
use swage_core::GatewayError;
use swage_protocol::client::question::{
    QuestionOwner, QuestionPlace, QuestionSubject, RememberedFor,
};
use swage_protocol::client::resource::{Resource, ResourceItem, Standing};
use swage_protocol::client::schedule::SessionPolicy;
use swage_storage::{ApprovalRequest, NewApprovalRequest, Schedule};
use swage_tool::run_access::RunAccess;
use uuid::Uuid;

use super::{waiting, wording};
use crate::state::AppState;
use crate::turn::Limits;

/// What the person has allowed every run of the schedule, oldest first.
pub(crate) async fn allowed(
    state: &AppState,
    schedule_id: Uuid,
) -> Result<Vec<QuestionSubject>, GatewayError> {
    Ok(state
        .storage
        .every_remembered_answer()
        .await?
        .into_iter()
        .filter(|stored| stored.answer.remembered_for == RememberedFor::Schedule { schedule_id })
        .map(|stored| stored.answer.subject)
        .collect())
}

/// What the person did not allow the schedules there are, each as the latest
/// question about it: refused, or run out with no answer.
pub(crate) async fn refused(state: &AppState) -> Result<Vec<ApprovalRequest>, GatewayError> {
    let schedules = state.storage.list_schedules().await?;
    let mut asked = state.storage.list_approvals().await?;
    asked.sort_by_key(|question| std::cmp::Reverse(question.created_at));
    let mut refused = Vec::new();
    for schedule in schedules {
        let allowed = allowed(state, schedule.id).await?;
        let mut seen: Vec<QuestionSubject> = Vec::new();
        for question in &asked {
            let about = question.place.as_ref().and_then(|place| place.schedule_id);
            // One that offers nothing was withdrawn, and says nothing of what
            // the person decided.
            if about != Some(schedule.id) || question.offered.is_empty() {
                continue;
            }
            let wanted = question.subject.allows();
            let settled_since = wanted
                .iter()
                .all(|one| seen.contains(one) || allowed.iter().any(|allowed| allowed.covers(one)));
            seen.extend(wanted);
            if !settled_since && waiting::allowable_after_all(question) {
                refused.push(question.clone());
            }
        }
    }
    Ok(refused)
}

/// Who puts a question about a schedule, and where.
#[derive(Clone)]
struct Asker {
    conversation: Uuid,
    agent_id: String,
    call: (Option<String>, Option<Value>),
    place: QuestionPlace,
}

/// Ask the person, once and for every run of `schedule` as it now is, for
/// what of `needs` waits for their yes, and return what was asked for. `call`
/// is the call of `agent_id` in `session_id` that named it, made in `turn_id`.
///
/// A schedule has one such question open at most: one still waiting is
/// replaced by one that says what the schedule now does and asks for
/// everything it is waiting for.
pub(crate) async fn ask(
    state: &AppState,
    session_id: Uuid,
    agent_id: &str,
    turn_id: Option<Uuid>,
    schedule: &Schedule,
    needs: &[Resource],
    call: (String, Value),
) -> Result<Vec<Resource>, GatewayError> {
    if needs.is_empty() {
        let asked = put_together(state, schedule, &[], None).await?;
        return Ok(asked.unwrap_or_default());
    }
    let RunsAs {
        place,
        access,
        switched_off,
    } = runs_as(state, session_id, schedule).await?;
    if switched_off {
        return Ok(Vec::new());
    }
    let remembered = state.storage.remembered_answers(place.clone()).await?;
    let logins = state.secret_manager.usable_logins().await?;
    let mut waits: Vec<Resource> = Vec::new();
    for named in needs {
        // A login is known by its id: the name is only how the call says it.
        let needed = match &named.item {
            ResourceItem::Login { name, .. } => match crate::login::named(&logins, name) {
                Ok(login) => crate::login::resource(login),
                Err(_) => continue,
            },
            _ => crate::turn::access::placed(named),
        };
        let subject = QuestionSubject::for_resource(&needed);
        if access.standing(&needed) == Standing::MustAsk
            && !remembered
                .iter()
                .any(|stored| stored.answer.subject.covers(&subject))
            && !waits.contains(&needed)
        {
            waits.push(needed);
        }
    }
    let asker = Asker {
        conversation: crate::resumption::conversation_of(state, session_id).await?,
        agent_id: agent_id.to_owned(),
        call: (Some(call.0), Some(call.1)),
        place: QuestionPlace {
            // A fresh run opens a session of its own; until there is one,
            // the question is the maker's.
            session_id: match place.session_id {
                own if own.is_nil() => session_id,
                continued => continued,
            },
            turn_id,
            ..place
        },
    };
    let asked = put_together(state, schedule, &waits, Some(asker)).await?;
    Ok(asked.unwrap_or(waits))
}

/// Say what `schedule` now does in the question open about it, where there is
/// one: the person who changed it has not answered it by that.
pub(crate) async fn ask_as_it_now_is(
    state: &AppState,
    schedule: &Schedule,
) -> Result<(), GatewayError> {
    put_together(state, schedule, &[], None).await?;
    Ok(())
}

/// Why a question about a schedule ended without an answer.
const CHANGED: &str = "the schedule was changed before an answer";
const DELETED: &str = "the schedule was deleted before an answer";

/// The open questions about the schedules `ids` name that no turn waits on,
/// each with the conversation it belongs to.
async fn open_about(
    state: &AppState,
    ids: &[Uuid],
) -> Result<Vec<(Uuid, ApprovalRequest)>, GatewayError> {
    let pending = state.storage.list_all_pending().await?;
    Ok(pending
        .into_iter()
        .filter_map(|question| {
            let about = question.place.as_ref()?.schedule_id?;
            match question.owner {
                QuestionOwner::Session(asked_in) if ids.contains(&about) => {
                    Some((asked_in, question))
                }
                _ => None,
            }
        })
        .collect())
}

/// The question can show an excerpt, so even equal prompts may describe
/// different work. Keep the identity of the whole definition with it.
fn about(schedule: &Schedule) -> Value {
    serde_json::json!({
        swage_storage::model::SCHEDULE_WORK_KEY: swage_storage::model::schedule_work_digest(schedule)
    })
}

impl Asker {
    fn from_question(conversation: Uuid, question: &ApprovalRequest) -> Self {
        Self {
            conversation,
            agent_id: question.agent_id.clone(),
            // The call supplied with the earlier question can show the
            // old script. Only a fresh call describes this edit.
            call: (None, None),
            place: question.place.clone().unwrap_or_default(),
        }
    }
}

/// A refusal stays a refusal across an edit, and an open run question cannot
/// silently cover edited schedule work either. If the schedule changed since
/// the question was asked, put the current work before the person without
/// counting the old card's yes.
pub(super) async fn still_current(
    state: &AppState,
    conversation: Uuid,
    question: &ApprovalRequest,
) -> Result<bool, GatewayError> {
    let schedule_id = match &question.subject {
        QuestionSubject::ScheduleNeeds { schedule_id, .. } => Some(*schedule_id),
        QuestionSubject::ToolCall { .. }
        | QuestionSubject::Skill { .. }
        | QuestionSubject::Location { .. }
        | QuestionSubject::Site { .. }
        | QuestionSubject::Secret { .. }
        | QuestionSubject::Resource { .. } => {
            question.place.as_ref().and_then(|place| place.schedule_id)
        }
        QuestionSubject::SignIn { .. }
        | QuestionSubject::Unsandboxed
        | QuestionSubject::Unrestricted
        | QuestionSubject::KeepChange { .. } => None,
    };
    let Some(schedule_id) = schedule_id else {
        return Ok(true);
    };
    let Some(schedule) = state.storage.get_schedule(schedule_id).await? else {
        return Ok(false);
    };
    let recorded = question
        .context
        .as_ref()
        .and_then(|context| context.get(swage_storage::model::SCHEDULE_WORK_KEY));
    if recorded == Some(&swage_storage::model::schedule_work_digest(&schedule)) {
        return Ok(true);
    }
    if question.state == swage_storage::ApprovalState::Pending
        && let Some(asked_in) = question.session_id
        && state
            .storage
            .withdraw_session_question(asked_in, question.id, CHANGED)
            .await?
    {
        super::deadline::announce_closed(state, asked_in, question).await;
    }
    let needs: Vec<Resource> = match &question.subject {
        QuestionSubject::ScheduleNeeds { needs, .. } => needs.clone(),
        other => other.resource().into_iter().collect(),
    };
    if !needs.is_empty() {
        let conversation =
            super::notice::conversation(state, Some(conversation), Some(&schedule)).await?;
        let asker = Asker::from_question(conversation, question);
        put_together(state, &schedule, &needs, Some(asker)).await?;
    }
    Ok(false)
}

/// Put one question for everything `schedule` waits for, `more` included, in
/// place of the one open about it, and return what it asks for. `None` where
/// the question that is open already says and asks all of it, or where there
/// is nothing to ask.
///
/// What a run came upon and asked for by itself has its own question, which
/// covers every later run too, so it is not asked for again here.
async fn put_together(
    state: &AppState,
    schedule: &Schedule,
    more: &[Resource],
    asker: Option<Asker>,
) -> Result<Option<Vec<Resource>>, GatewayError> {
    let question = loop {
        let open = open_about(state, &[schedule.id]).await?;
        let mut needs: Vec<Resource> = Vec::new();
        let (mut earlier, mut by_themselves) = (Vec::new(), Vec::new());
        for (asked_in, question) in open {
            match &question.subject {
                QuestionSubject::ScheduleNeeds { needs: asked, .. } => {
                    for need in asked {
                        if !needs.contains(need) {
                            needs.push(need.clone());
                        }
                    }
                    earlier.push((asked_in, question));
                }
                subject => by_themselves.push(subject.clone()),
            }
        }
        let before = needs.len();
        for need in more {
            let subject = QuestionSubject::for_resource(need);
            if !needs.contains(need) && !by_themselves.iter().any(|asked| asked.covers(&subject)) {
                needs.push(need.clone());
            }
        }
        if needs.is_empty() {
            return Ok(None);
        }
        let context = Some(about(schedule));
        let says_it_all = needs.len() == before
            && matches!(&earlier[..], [(_, question)] if question.context == context);
        if says_it_all {
            return Ok(None);
        }
        let asker = match (&asker, earlier.last()) {
            (Some(asker), _) => asker.clone(),
            (None, Some((conversation, question))) => Asker::from_question(*conversation, question),
            (None, None) => return Ok(None),
        };
        let prompt = wording::schedule_needs(schedule, &needs);
        let subject = QuestionSubject::ScheduleNeeds {
            schedule_id: schedule.id,
            needs,
        };
        let asked = NewApprovalRequest {
            owner: QuestionOwner::Session(asker.conversation),
            agent_id: asker.agent_id,
            offered: subject.offered_scopes(&asker.place),
            prompt,
            subject,
            tool_name: asker.call.0,
            tool_arguments: asker.call.1,
            hook_name: None,
            context,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(asker.place),
        };
        let replaced = earlier
            .iter()
            .map(|(asked_in, question)| (*asked_in, question.id))
            .collect();
        // One answered since it was read is no longer replaced, and what is
        // left to ask is worked out again.
        if let Some(question) = state
            .storage
            .replace_session_questions(replaced, CHANGED, asked)
            .await?
        {
            for (asked_in, question) in &earlier {
                super::deadline::announce_closed(state, *asked_in, question).await;
            }
            break question;
        }
    };
    waiting::put(state, &question).await;
    match question.subject {
        QuestionSubject::ScheduleNeeds { needs, .. } => Ok(Some(needs)),
        _ => Ok(None),
    }
}

/// Close every question left open about schedules that are deleted, since
/// nothing is left for a yes to allow.
pub(crate) async fn withdraw_about(state: &AppState, deleted: &[Uuid]) -> Result<(), GatewayError> {
    if deleted.is_empty() {
        return Ok(());
    }
    for (asked_in, question) in open_about(state, deleted).await? {
        if state
            .storage
            .withdraw_session_question(asked_in, question.id, DELETED)
            .await?
        {
            super::deadline::announce_closed(state, asked_in, &question).await;
        }
    }
    Ok(())
}

/// Where a schedule's runs will ask, and what they stand towards.
struct RunsAs {
    /// With no session where each run opens its own.
    place: QuestionPlace,
    access: RunAccess,
    /// Whether the person has switched questions off there.
    switched_off: bool,
}

/// Keep the limits of the agent changing or resuming this schedule. A
/// person resuming it hands on nothing. A person's edit makes it their own.
pub(crate) async fn keep_limits(
    state: &AppState,
    schedule: &Schedule,
    limits: Limits,
) -> Result<Option<Value>, GatewayError> {
    limits
        .kept_for_later(state, schedule.limits_handed_on.as_ref(), async {
            Ok(runs_in(state, schedule).await?.place)
        })
        .await
}

/// Only the run takes up remembered answers. Forget therefore reaches
/// every later run, even across edits and pauses.
pub(crate) async fn limits_now(
    state: &AppState,
    schedule: &Schedule,
) -> Result<Limits, GatewayError> {
    if schedule.limits_handed_on.is_none() {
        return Ok(Limits::NONE);
    }
    let runs = runs_in(state, schedule).await?;
    Limits::start_kept_work(state, schedule.limits_handed_on.as_ref(), &runs.place).await
}

/// Where a schedule's runs work.
struct RunsIn {
    /// With no session where each run opens its own.
    place: QuestionPlace,
    topic: swage_storage::Topic,
    agent_id: String,
    /// The conversation they go on in, where they do.
    continued: Option<swage_storage::Session>,
}

/// The topic the schedule's runs work in.
pub(crate) async fn topic_of(state: &AppState, schedule: &Schedule) -> Result<Uuid, GatewayError> {
    Ok(runs_in(state, schedule).await?.topic.id)
}

async fn runs_in(state: &AppState, schedule: &Schedule) -> Result<RunsIn, GatewayError> {
    let (topic_id, agent_id, continued) = match &schedule.session_policy {
        SessionPolicy::Fresh { topic_id, agent_id } => {
            let topic_id = match topic_id {
                Some(id) => *id,
                None => state.topic_store.general_scope().await?.id,
            };
            (topic_id, agent_id.clone(), None)
        }
        SessionPolicy::Continuation { session_id } => {
            let session = state
                .storage
                .get_session(*session_id)
                .await?
                .ok_or(GatewayError::ConversationNotFound { id: *session_id })?;
            (session.topic_id, session.agent_id.clone(), Some(session))
        }
    };
    let topic = state
        .topic_store
        .get(topic_id)
        .await?
        .ok_or(GatewayError::TopicNotFound { id: topic_id })?;
    let place = QuestionPlace {
        // What was allowed the conversation that makes the schedule was not
        // allowed a run with a session of its own.
        session_id: (continued.as_ref()).map_or(Uuid::nil(), |session| session.id),
        topic_id: (!topic.is_general).then_some(topic.id),
        schedule_id: Some(schedule.id),
        task_id: None,
        agent_id: Some(agent_id.clone()),
        turn_id: None,
    };
    Ok(RunsIn {
        place,
        topic,
        agent_id,
        continued,
    })
}

/// Where the schedule's runs will ask, and what they will stand towards
/// things as: what their scope starts a session with, and no freer than the
/// conversation of `session_id`, which makes the schedule.
async fn runs_as(
    state: &AppState,
    session_id: Uuid,
    schedule: &Schedule,
) -> Result<RunsAs, GatewayError> {
    let RunsIn {
        place,
        topic,
        agent_id,
        continued,
    } = runs_in(state, schedule).await?;
    let config = crate::turn::load_session_config(state, &topic.location(), &agent_id)?;
    let theirs = match &continued {
        Some(session) => crate::permission_preset::session_choice(state, session).await?,
        None => config.permission_choice(),
    };
    // Its runs are held to the conversation that makes it and to whatever
    // holds that one (`crate::permission_preset::limit_of`).
    let behind = crate::work_behind::of_session(state, session_id).await?;
    let runs = crate::permission_preset::for_session_opened_by(state, theirs, &behind).await?;
    let mut access = RunAccess {
        preset: runs.preset,
        asks: crate::turn::access::waits_for_a_yes(state, &config),
        ..RunAccess::default()
    };
    crate::login::add_to(
        &mut access,
        &state.secret_manager.usable_logins().await?,
        &agent_id,
    );
    Ok(RunsAs {
        place,
        access,
        switched_off: config.dangerously_skip_permissions,
    })
}

/// Tell the person what changed and what they can take back.
pub(crate) async fn say_kept(
    state: &AppState,
    session_id: Option<Uuid>,
    before: &Schedule,
    schedule: &Schedule,
) -> Result<(), GatewayError> {
    if schedule.message == before.message
        && schedule.script == before.script
        && schedule.gate == before.gate
    {
        return Ok(());
    }
    let allowed = allowed(state, schedule.id).await?;
    if allowed.is_empty() {
        return Ok(());
    }
    let conversation = super::notice::conversation(state, session_id, Some(schedule)).await?;
    let content = wording::schedule_keeps(before, schedule, &allowed);
    super::notice::tell(state, conversation, content).await
}

#[cfg(test)]
mod tests;
