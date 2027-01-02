//! The conversation side of an agent asking for information. A live call
//! receives the answers it waited for directly. Everything else is delivered
//! through the same durable queue as a steer or a resumed permission request.

pub(crate) mod chats;
pub(crate) mod words;

use std::time::Duration;

use async_trait::async_trait;
use swage_agent::{
    AgentError,
    context::TurnExecutionContext,
    continuation::{CompletedReply, Continuation, ContinueTurn, ReplyText},
};
use swage_config::model::ExperimentationConfig;
use swage_core::{GatewayError, StorageError};
use swage_protocol::client::agent_question::{AgentQuestion, PersonAnswer, QuestionWording};
use swage_storage::{
    MessageOrigin, Storage, ThreadStore,
    agent_questions::{Change, Changed, Edit, Notice, Record, Refused, Scope},
};
use uuid::Uuid;

use crate::{
    experimentation::{LOCATION_OPEN_QUESTIONS_REQUEST, select_session_value},
    resumption,
    service::announce_session_updated,
    state::AppState,
    websocket::ServerEvent,
};

/// A question as a call leaves it.
pub(crate) struct Settled {
    pub(crate) id: String,
    row: Record,
    left: Left,
}

enum Left {
    /// As the record says: open, waiting with the conversation or withdrawn.
    Recorded {
        attended: bool,
    },
    Answered {
        answer: PersonAnswer,
        /// The wording it was given to, where that is no longer the question's.
        seen: Option<QuestionWording>,
    },
    TimeRanOut,
    /// The person sent a message of their own, and the call stayed no longer.
    Released,
}

impl Settled {
    pub(crate) fn told(&self) -> words::Touched<'_> {
        use words::Outcome;
        let outcome = match &self.left {
            Left::Recorded { .. } if !self.row.open() => Outcome::Withdrawn,
            Left::Recorded { .. } if !self.row.view.waiting => Outcome::Open,
            Left::Recorded { attended: true } => Outcome::WaitsAfterFinishing,
            Left::Recorded { attended: false } => Outcome::WaitsUnattended,
            Left::Answered { answer, seen } => Outcome::Answered {
                answer,
                seen: seen.as_ref(),
            },
            Left::TimeRanOut => Outcome::TimeRanOut,
            Left::Released => Outcome::MessageInstead,
        };
        words::Touched {
            id: &self.id,
            wording: &self.row.view.wording,
            outcome,
        }
    }
}

/// The name an agent has for a question.
fn id_of(row: &Record) -> String {
    format!("q{}", row.number)
}

/// The question an agent means by `id`.
pub(crate) fn number_of(id: &str) -> Option<u32> {
    id.trim().strip_prefix('q')?.parse().ok()
}

/// Apply an agent's edits and stay for the answers it cannot go on without.
/// The time limit, and whether a call can stay at all, come from Swage.
/// `call` is the record of the call, which says after a crash whether the
/// agent had the answer.
pub(crate) async fn ask(
    state: &AppState,
    turn_id: Uuid,
    call: Option<Uuid>,
    edits: Vec<Edit>,
) -> Result<Result<Vec<Settled>, Refused>, GatewayError> {
    let storage = state.storage.as_ref();
    let Some(turn) = storage.get_turn(turn_id).await? else {
        return Ok(Err(Refused::Closed));
    };
    let Some(thread) = ThreadStore::get(storage, turn.thread_id).await? else {
        return Ok(Err(Refused::Closed));
    };
    let ownership = state.turn_ownership.session(thread.session_id);
    if ownership.is_stopping(turn_id).await {
        return Ok(Err(Refused::Closed));
    }
    let attended = turn.attribution.attended;
    let route = if edits.iter().any(|edit| matches!(edit, Edit::Ask { .. })) {
        chats::route(state, thread.session_id, turn_id).await?
    } else {
        Default::default()
    };
    let hold = attended && !finishing(storage, turn_id).await?;
    let to_hold: Vec<bool> = edits
        .iter()
        .map(|edit| {
            hold && matches!(
                edit,
                Edit::Ask { wait: true, .. }
                    | Edit::Revise {
                        wait: Some(true),
                        ..
                    }
            )
        })
        .collect();
    let change = Change::Edit {
        turn: turn_id,
        hold,
        edits,
        route,
        minutes: state.active_config().runtime.hitl.question_minutes,
    };
    let mut signals = state.broadcast.subscribe();
    let rows = match storage.change_agent_questions(change).await? {
        Ok(rows) => rows,
        Err(reason) => return Ok(Err(reason)),
    };
    let mut stay = Stay {
        state,
        turn: turn_id,
        questions: rows
            .iter()
            .filter(|row| row.holds_call())
            .map(|row| row.view.id)
            .collect(),
    };
    let mut settled = Vec::new();
    for (row, to_hold) in rows.into_iter().zip(to_hold) {
        publish(state, &row).await;
        if row.open() {
            chats::tell_of(state, &row);
        }
        settled.push(Settled {
            id: id_of(&row),
            // A message the person had already sent is what it goes on with.
            left: if to_hold && !row.holds_call() {
                Left::Released
            } else {
                Left::Recorded { attended }
            },
            row,
        });
    }
    while !stay.questions.is_empty() {
        match signals.recv().await {
            Ok(ServerEvent::SessionUpdated { session_id }) if session_id == thread.session_id => {}
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                return Ok(Err(Refused::Closed));
            }
            Ok(_) => continue,
        }
        let Some(now) = read(state, Scope::Turn(turn_id)).await else {
            return Ok(Err(Refused::Closed));
        };
        for question in &mut settled {
            let id = question.row.view.id;
            if !stay.questions.contains(&id) {
                continue;
            }
            let Some(row) = now.iter().find(|row| row.view.id == id) else {
                return Ok(Err(Refused::Closed));
            };
            question.row = row.clone();
            if row.holds_call() {
                continue;
            }
            question.left = match row.arrivals.iter().find(|notice| notice.waiting) {
                Some(notice) => {
                    if !take(state, row, notice, call).await {
                        return Ok(Err(Refused::Closed));
                    }
                    match &notice.answer {
                        Some(answer) => Left::Answered {
                            answer: answer.clone(),
                            seen: changed_wording(row, notice)?.cloned(),
                        },
                        None => Left::TimeRanOut,
                    }
                }
                None if row.withdrawn() => Left::Recorded { attended },
                // Still to be answered, or answered once this call no longer
                // stayed for it, so that the answer comes as a message.
                None if row.open() || row.answered() => Left::Released,
                // Stopped, which takes every question back.
                None => return Ok(Err(Refused::Closed)),
            };
            stay.questions.retain(|held| *held != id);
        }
    }
    Ok(Ok(settled))
}

/// The questions a call stays for. A call that goes away before they are
/// settled, as when its program takes it back, leaves them to the turn: none
/// of them waits on a call that is no longer there, and what has come for it
/// reaches the agent as a message.
struct Stay<'a> {
    state: &'a AppState,
    turn: Uuid,
    questions: Vec<Uuid>,
}

impl Drop for Stay<'_> {
    fn drop(&mut self) {
        // A turn that Swage's closing interrupts leaves what waits with the
        // conversation.
        if self.questions.is_empty()
            || self
                .state
                .turn_shutdown_started
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        let (state, turn) = (self.state.clone(), self.turn);
        let questions = std::mem::take(&mut self.questions);
        tokio::spawn(async move {
            let left = change(&state, Change::Abandon { turn, questions }).await;
            for row in left.into_iter().flatten().flatten() {
                publish(&state, &row).await;
            }
        });
    }
}

/// Ask the store until it answers. None once Swage is closing.
async fn until_stored<T, E: std::fmt::Display, F: Future<Output = Result<T, E>>>(
    state: &AppState,
    work: impl Fn(AppState) -> F,
) -> Option<T> {
    let mut delay = Duration::from_millis(100);
    loop {
        match work(state.clone()).await {
            Ok(done) => return Some(done),
            Err(error) => tracing::warn!(%error, "trying again to settle a question"),
        }
        tokio::select! {
            () = state.shutdown_signal.cancelled() => return None,
            () = tokio::time::sleep(delay) => {}
        }
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}

async fn read(state: &AppState, scope: Scope) -> Option<Vec<Record>> {
    until_stored(state, move |state| {
        let scope = scope.clone();
        async move { state.storage.agent_questions(scope).await }
    })
    .await
}

async fn change(state: &AppState, change: Change) -> Option<Changed> {
    until_stored(state, move |state| {
        let change = change.clone();
        async move { state.storage.change_agent_questions(change).await }
    })
    .await
}

/// Whether the turn has given its reply and is settling what becomes of the
/// questions it was then shown. Nothing it asks from there on holds the turn
/// open, until it takes the work up again. A later request says so
/// ([`Review::work_goes_on`]), and another tool called in this one shows it.
async fn finishing(storage: &dyn Storage, turn: Uuid) -> Result<bool, StorageError> {
    let questions = storage.agent_questions(Scope::Turn(turn)).await?;
    let Some(shown_at) = questions.iter().filter_map(Record::settling_since).max() else {
        return Ok(false);
    };
    let calls = storage.list_tool_calls_by_turn(turn).await?;
    Ok(calls
        .iter()
        .all(|call| call.tool == words::TOOL || call.created_at <= shown_at))
}

/// The wording a notice belongs to, where the question has changed since.
fn changed_wording<'a>(
    row: &'a Record,
    notice: &Notice,
) -> Result<Option<&'a QuestionWording>, GatewayError> {
    if notice.revision == row.view.revision {
        return Ok(None);
    }
    seen_wording(row, notice).map(Some)
}

fn seen_wording<'a>(row: &'a Record, notice: &Notice) -> Result<&'a QuestionWording, GatewayError> {
    row.wording_at(notice.revision)
        .ok_or_else(|| GatewayError::RuntimeError("Missing question wording".into()))
}

/// Keep the notice until the result of `call` that brings it is on record,
/// and see that it is. Returns whether the call has it.
async fn take(state: &AppState, row: &Record, notice: &Notice, call: Option<Uuid>) -> bool {
    let (id, notice) = (row.view.id, notice.id);
    let taking = match call {
        Some(call) => Change::Taken { id, notice, call },
        None => Change::Queued { id, notice },
    };
    let taken = change(state, taking).await;
    if call.is_some() && taken.is_some() {
        tokio::spawn(follow(state.clone(), id, notice));
    }
    taken.is_some()
}

/// Wait until the call that took `notice` has ended, and deliver the notice
/// some other way where its result never reached the agent.
async fn follow(state: AppState, id: Uuid, notice: Uuid) {
    let mut delay = Duration::from_millis(100);
    loop {
        tokio::select! {
            () = state.shutdown_signal.cancelled() => return,
            () = tokio::time::sleep(delay) => {}
        }
        delay = (delay * 2).min(Duration::from_secs(5));
        let rows = match state.storage.agent_questions(Scope::One(id)).await {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%id, %error, "could not check that an answer reached the agent");
                continue;
            }
        };
        let owed = rows
            .iter()
            .flat_map(|row| &row.arrivals)
            .find(|item| item.id == notice);
        match owed {
            Some(notice) if notice.taken_by.is_some() => {}
            Some(_) => {
                deliver_soon(&state, id).await;
                return;
            }
            None => return,
        }
    }
}

/// Whether a question the agent of `thread` asked holds a call of `turn`.
pub(crate) async fn holds(
    state: &AppState,
    turn: Uuid,
    thread: Uuid,
) -> Result<bool, GatewayError> {
    let asked = state.storage.agent_questions(Scope::Turn(turn)).await?;
    Ok(asked
        .iter()
        .any(|row| row.holds_call() && row.view.thread_id == thread))
}

/// What the conversation shows of an answer that arrives as a message.
fn as_the_person_reads_it(seen: &QuestionWording, answer: Option<&PersonAnswer>) -> String {
    let question = seen.question.trim();
    let answer = match answer {
        None => {
            return format!(
                "No answer came in time to “{question}”. The agent goes on without it."
            );
        }
        Some(PersonAnswer::Text { text }) => text.trim().to_owned(),
        Some(PersonAnswer::UseJudgement) => "You decide.".to_owned(),
        Some(PersonAnswer::Choices { indices }) => indices
            .iter()
            .filter_map(|&index| seen.suggestions.get(index as usize))
            .map(|option| option.label.trim())
            .collect::<Vec<_>>()
            .join(", "),
    };
    format!("Answering “{question}”\n\n{answer}")
}

/// Bring the agent what has come of the question, other than what a call that
/// stays for it takes itself.
async fn deliver(state: &AppState, id: Uuid) -> Result<(), GatewayError> {
    let storage = state.storage.as_ref();
    let Some(row) = storage.agent_questions(Scope::One(id)).await?.pop() else {
        return Ok(());
    };
    let at_work = state
        .turn_ownership
        .session(row.view.session_id)
        .holder()
        .await
        == Some(row.view.turn_id)
        && state
            .storage
            .get_turn(row.view.turn_id)
            .await?
            .is_some_and(|turn| !turn.state.is_terminal());
    // A call may have taken the answer, and its turn ended, since.
    let Some(row) = storage.agent_questions(Scope::One(id)).await?.pop() else {
        return Ok(());
    };
    let view = &row.view;
    for notice in &row.arrivals {
        if notice.taken_by.is_some() {
            continue;
        }
        // Word that the time ran out waits for the turn to come to its end
        // ([`Review`]): an answer can still come first, and then there is
        // nothing to say.
        if at_work && (notice.waiting || notice.answer.is_none()) {
            continue;
        }
        // Keep the submitted data paired with the copy it belongs to.
        // In particular a later revision must not relabel a choice.
        let seen = seen_wording(&row, notice)?;
        let word = match &notice.answer {
            Some(answer) => {
                let now = changed_wording(&row, notice)?.map(|_| &view.wording);
                words::answer_message(&id_of(&row), seen, now, answer)
            }
            None => words::time_limit_message(&id_of(&row), seen),
        };
        let mut asked_at: Vec<_> = notice.answered_from.iter().cloned().collect();
        for copy in &row.chats {
            if copy.revision == notice.revision
                && copy.delivered_at.is_some()
                && !asked_at.contains(&copy.chat)
            {
                asked_at.push(copy.chat.clone());
            }
        }
        let schedules: Vec<_> = row
            .route
            .schedules
            .iter()
            .map(|run| run.schedule_id)
            .collect();
        let answer = resumption::Answered {
            kind: "agent_question",
            id: notice.id,
            asked_in: Some(view.turn_id),
            schedules: &schedules,
            schedule_routing: Some(&row.route.schedules),
            asked_at,
            answered_from: notice.answered_from.clone(),
            word: &word,
            shown: Some(as_the_person_reads_it(seen, notice.answer.as_ref())),
        };
        let origin = if notice.answer.is_some() {
            MessageOrigin::User
        } else {
            MessageOrigin::Platform
        };
        resumption::queue_answer(
            state,
            view.session_id,
            answer,
            origin,
            Some(&row.route.links),
        )
        .await?;
        let queued = Change::Queued {
            id: view.id,
            notice: notice.id,
        };
        let _recorded = state.storage.change_agent_questions(queued).await?;
    }
    Ok(())
}

/// Make a change to a question known. The store has the change, so what fails
/// here is tried again rather than reported to whoever made it.
pub(crate) async fn publish(state: &AppState, row: &Record) {
    announce_session_updated(&state.broadcast, row.view.session_id);
    arm(state, &row.view);
    if !row.arrivals.is_empty() {
        deliver_soon(state, row.view.id).await;
    }
}

/// Deliver what has come of a question, trying again until it is delivered or
/// Swage closes, which leaves it for the next start. Returns once it has been
/// tried, whether or not that worked.
///
/// Boxed because a delivery can start a turn, and a turn can deliver.
fn deliver_soon(state: &AppState, id: Uuid) -> futures::future::BoxFuture<'static, ()> {
    let (tried, first) = tokio::sync::oneshot::channel();
    let tried = std::sync::Arc::new(std::sync::Mutex::new(Some(tried)));
    let state = state.clone();
    tokio::spawn(async move {
        until_stored(&state, |state| {
            let tried = tried.clone();
            async move {
                let delivered = deliver(&state, id).await;
                if let Some(tried) = tried.lock().ok().and_then(|mut tried| tried.take()) {
                    let _ = tried.send(());
                }
                delivered
            }
        })
        .await;
    });
    Box::pin(async move {
        let _ = first.await;
    })
}

/// Deliver what is still owed of the questions of a turn that has ended.
pub(crate) async fn deliver_owed(state: &AppState, turn: Uuid) {
    let rows = match state.storage.agent_questions(Scope::Turn(turn)).await {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%turn, %error, "could not read the questions of a turn that ended");
            let state = state.clone();
            tokio::spawn(async move {
                let rows = read(&state, Scope::Turn(turn)).await;
                for row in rows.into_iter().flatten() {
                    deliver_soon(&state, row.view.id).await;
                }
            });
            return;
        }
    };
    for row in rows.iter().filter(|row| !row.arrivals.is_empty()) {
        deliver_soon(state, row.view.id).await;
    }
}

fn arm(state: &AppState, view: &AgentQuestion) {
    let Some(deadline) = view.deadline else {
        return;
    };
    let state = state.clone();
    let (id, session) = (view.id, view.session_id);
    let mut signals = state.broadcast.subscribe();
    tokio::spawn(async move {
        loop {
            let delay = (deadline - chrono::Utc::now()).to_std().unwrap_or_default();
            tokio::select! {
                () = state.shutdown_signal.cancelled() => return,
                () = tokio::time::sleep(delay) => {}
                signal = signals.recv() => match signal {
                    Ok(ServerEvent::SessionUpdated {session_id}) if session_id == session => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                    Ok(_) => continue,
                }
            }
            let known = read(&state, Scope::One(id)).await;
            let Some(row) = known.and_then(|mut rows| rows.pop()) else {
                return;
            };
            if row.view.deadline == Some(deadline) {
                continue;
            }
            if row.view.timed_out {
                announce_session_updated(&state.broadcast, session);
                deliver_soon(&state, id).await;
            }
            return;
        }
    });
}

/// Take up the open questions as the gateway starts: their clocks, the chats
/// that are still to have them whole, and the answers still to be delivered.
pub(crate) async fn restore(state: &AppState) -> Result<(), StorageError> {
    for row in state.storage.agent_questions(Scope::Open).await? {
        arm(state, &row.view);
        chats::finish_telling(state, &row);
    }
    let due = state
        .storage
        .agent_questions(Scope::PendingDelivery)
        .await?;
    let state = state.clone();
    tokio::spawn(async move {
        for row in due {
            deliver_soon(&state, row.view.id).await;
        }
    });
    Ok(())
}

/// Shows an agent that finishes the questions it left open without waiting,
/// each of them once. A turn that owes an account of its work gives that
/// first.
pub(crate) struct Review {
    pub(crate) state: AppState,
    pub(crate) experimentation: ExperimentationConfig,
}

impl Review {
    /// Tell an agent that has come to its end of each wait whose time ran out
    /// while it worked, so that what it says last takes that in.
    async fn time_ran_out(&self, rows: &[Record]) -> Result<Option<Continuation>, AgentError> {
        let mut told = Vec::new();
        for row in rows {
            for notice in row
                .arrivals
                .iter()
                .filter(|notice| notice.answer.is_none() && !notice.waiting)
            {
                let seen = row.wording_at(notice.revision).unwrap_or(&row.view.wording);
                told.push((id_of(row), seen));
                let (id, notice) = (row.view.id, notice.id);
                let change = Change::Queued { id, notice };
                let _recorded = self.state.storage.change_agent_questions(change).await?;
            }
        }
        let unanswered: Vec<_> = told.iter().map(|(id, seen)| (id.as_str(), *seen)).collect();
        Ok((!unanswered.is_empty()).then(|| Continuation {
            prompt: words::time_limit_after_reply(&unanswered),
            text: ReplyText::Stream,
        }))
    }
}

/// How the request to settle open questions is worded, by variant name.
type QuestionRequest = fn(&[words::Listed<'_>]) -> String;
const REQUESTS: [(&str, QuestionRequest); 1] = [("authored", words::open_questions)];

#[async_trait]
impl ContinueTurn for Review {
    async fn after_reply(
        &self,
        reply: CompletedReply<'_>,
    ) -> Result<Option<Continuation>, AgentError> {
        if reply.closing_account_due {
            return Ok(None);
        }
        let turn = reply.execution.turn_id;
        let questions = self
            .state
            .storage
            .agent_questions(Scope::Turn(turn))
            .await?;
        if let Some(expired) = self.time_ran_out(&questions).await? {
            return Ok(Some(expired));
        }
        if !questions.iter().any(Record::to_review) {
            return Ok(None);
        }
        // Chosen first, so that the record says a question was shown only
        // once there is a request to show it in.
        let request = select_session_value(
            &self.state,
            &self.experimentation,
            LOCATION_OPEN_QUESTIONS_REQUEST,
            &REQUESTS,
            reply.execution.session_id,
            Some(turn),
        )
        .await
        .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
        let review = Change::Review { turn };
        let rows = match self.state.storage.change_agent_questions(review).await? {
            Ok(rows) if !rows.is_empty() => rows,
            _ => return Ok(None),
        };
        let ids: Vec<_> = rows.iter().map(id_of).collect();
        let listed: Vec<_> = rows
            .iter()
            .zip(&ids)
            .map(|(row, id)| words::Listed {
                id,
                wording: &row.view.wording,
                answer_begun: row.view.drafting,
            })
            .collect();
        Ok(Some(Continuation {
            prompt: request(&listed),
            text: ReplyText::OnlyWithWork {
                besides: words::TOOL,
            },
        }))
    }

    async fn work_goes_on(&self, execution: &TurnExecutionContext) -> Result<(), AgentError> {
        let change = Change::WorkGoesOn {
            turn: execution.turn_id,
        };
        let _recorded = self.state.storage.change_agent_questions(change).await?;
        Ok(())
    }
}

#[cfg(test)]
mod exchange_tests;
#[cfg(test)]
pub(crate) mod tests;
