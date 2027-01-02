//! A settled command replays without touching membership or followers.
//! Each action commits its result in the same transaction as the board write.

use std::sync::atomic::Ordering;

use serde_json::{Value, json};
use swage_protocol::client::workflow::board::{BoardDestination, BoardPostRequest, BoardSetup};
use swage_storage::{
    ActingAgent, BoardRefusal, NewWorkflowJournalIntent, SessionOrigin, SpecialistOutcome,
    WorkflowJournalRecord,
};
use swage_workflow::{
    DiscussionOpen, SpecialistReply, SpecialistRequest, SpecialistResult, journal_args_hash,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{Outcome, Run};
use crate::error::ApiError;
use crate::state::AppState;
use crate::websocket::ServerEvent;
use crate::workflow::board::{BoardAccess, BoardCaller, opening_directory};
use crate::workflow::host::{BoardAction, WORK_STOPPED};
use crate::workflow::journal::journal_entry_at;
use crate::workflow::store_retry::StepRetry;

pub(super) async fn execute(
    run: &Run,
    action: BoardAction,
    stop: &CancellationToken,
) -> Outcome<Result<Value, String>> {
    // Admission is the boundary: the loop has just turned away a call whose
    // work was stopped. Once admitted, finish recording the outcome.
    let seq = run.next_seq();
    let request = json!(action);
    let hash = journal_args_hash(&request);
    let existing = journal_entry_at(&run.replay, seq);
    if existing.is_some_and(|entry| entry.kind != "board" || entry.args_hash != hash) {
        return Outcome::Direct(Err("NondeterministicReplayError".into()));
    }
    run.take_seq();
    if matches!(&action, BoardAction::Open { setup } if !setup.specialists.is_empty()) {
        run.admission
            .lock()
            .expect("host command admission")
            .offers_specialists
            .store(true, Ordering::SeqCst);
    }
    if run.withdraws(existing) {
        return Outcome::Ordered(seq, Err(WORK_STOPPED.into()));
    }
    let entry_id = match existing {
        Some(entry) if entry.status == "completed" => {
            return Outcome::Ordered(
                seq,
                entry
                    .result
                    .clone()
                    .ok_or_else(|| "missing board result".into()),
            );
        }
        Some(entry) if entry.status == "failed" => {
            return Outcome::Ordered(
                seq,
                Err(entry
                    .error_message
                    .clone()
                    .unwrap_or_else(|| "board command failed".into())),
            );
        }
        existing => {
            let recorded = existing.map(|entry| entry.id);
            let intent = NewWorkflowJournalIntent {
                run_id: run.run_id,
                seq,
                kind: "board".into(),
                args_hash: hash,
                // Compare every argument on replay, but the directory and
                // discussion belong on the board. A run's journal also
                // goes to observers and live subscribers.
                request: crate::workflow::journal::board_request(&request),
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            };
            if let Some(step) = request_step(&action) {
                let answer = step_of_a_request(run, recorded, intent, action, step, stop).await;
                return Outcome::Ordered(seq, answer);
            }
            match recorded {
                Some(entry_id) => entry_id,
                None => match run.state.create_workflow_journal_intent(intent).await {
                    Ok(intent) => intent.id,
                    Err(error) => return Outcome::Direct(Err(error.to_string())),
                },
            }
        }
    };

    let opened = match action {
        BoardAction::Open { setup } => open_board(run, entry_id, setup).await,
        BoardAction::OpenDiscussion(discussion) => open_discussion(run, entry_id, discussion)
            .await
            .map_err(|error| error.to_string()),
        BoardAction::TakeRequest(_)
        | BoardAction::OutstandingRequests
        | BoardAction::SettleRequest(_) => unreachable!("a step of a request was done above"),
    };
    let result = match opened {
        Ok(entry) => settled(run, entry),
        Err(message) => run
            .state
            .fail_workflow_journal_entry(entry_id, &message)
            .await
            .map_err(|error| error.to_string())
            .and(Err(message)),
    };
    Outcome::Ordered(seq, result)
}

fn settled(run: &Run, entry: WorkflowJournalRecord) -> Result<Value, String> {
    run.state.broadcast_terminal_workflow_entry(&entry);
    entry.result.ok_or_else(|| "missing board result".into())
}

/// What an action does for a request to a specialist, where it is a step of
/// one, in words for the record of a store that did not take it.
fn request_step(action: &BoardAction) -> Option<&'static str> {
    match action {
        BoardAction::Open { .. } | BoardAction::OpenDiscussion(_) => None,
        BoardAction::TakeRequest(_) => Some("take up the request"),
        BoardAction::OutstandingRequests => Some("read which requests are open"),
        BoardAction::SettleRequest(_) => Some("post the reply"),
    }
}

/// Whoever asked is waiting for the reply, so a store that fails is tried
/// again, with the intent and the action each done once. What the board
/// refuses is final, and recorded as the step's answer.
async fn step_of_a_request(
    run: &Run,
    recorded: Option<Uuid>,
    intent: NewWorkflowJournalIntent,
    action: BoardAction,
    step: &str,
    stop: &CancellationToken,
) -> Result<Value, String> {
    let state = &run.state;
    let mut progress = StepProgress {
        entry_id: recorded,
        refusal: None,
    };
    let mut retry = StepRetry::default();
    loop {
        let error = match try_step(run, &mut progress, &intent, &action).await {
            Ok(Ok(entry)) => return settled(run, entry),
            Ok(Err(refusal)) => return Err(refusal),
            Err(error) => error,
        };
        if let Err(error) = retry.failed(state, run.run_id, step, error, stop).await {
            // The script hears this, so a replay must tell it the same.
            if error != WORK_STOPPED
                && let Some(id) = progress.entry_id
            {
                let _ = state.fail_workflow_journal_entry(id, &error).await;
            }
            return Err(error);
        }
    }
}

/// What earlier attempts at a step have already done.
struct StepProgress {
    entry_id: Option<Uuid>,
    refusal: Option<String>,
}

/// The outer error is the store's, the inner one the board's refusal.
async fn try_step(
    run: &Run,
    progress: &mut StepProgress,
    intent: &NewWorkflowJournalIntent,
    action: &BoardAction,
) -> Result<Result<WorkflowJournalRecord, String>, String> {
    let state = &run.state;
    let id = match progress.entry_id {
        Some(id) => id,
        None => {
            state
                .create_workflow_journal_intent(intent.clone())
                .await
                .map_err(|error| error.to_string())?
                .id
        }
    };
    progress.entry_id = Some(id);
    let refusal = match progress.refusal.clone() {
        Some(refusal) => refusal,
        None => {
            let done = match action {
                BoardAction::TakeRequest(request) => take_request(run, id, request).await?,
                BoardAction::SettleRequest(reply) => settle_request(run, id, reply).await?,
                _ => Ok(state
                    .storage
                    .outstanding_board_requests(run.run_id, id)
                    .await
                    .map_err(|error| error.to_string())?),
            };
            match done {
                Ok(entry) => return Ok(Ok(entry)),
                Err(refusal) => refusal,
            }
        }
    };
    progress.refusal = Some(refusal.clone());
    state
        .fail_workflow_journal_entry(id, &refusal)
        .await
        .map_err(|error| error.to_string())?;
    Ok(Err(refusal))
}

async fn open_board(
    run: &Run,
    entry_id: Uuid,
    setup: BoardSetup,
) -> Result<WorkflowJournalRecord, String> {
    let board = opening_directory(run.run_id, setup, |id| run.held_workers.contains_key(&id))?;
    run.state
        .storage
        .open_workflow_board(entry_id, board)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "The run has ended or already has a board.".into())
}

async fn open_discussion(
    run: &Run,
    entry_id: Uuid,
    discussion: DiscussionOpen,
) -> Result<WorkflowJournalRecord, ApiError> {
    let run_id = run.run_id;
    let caller = BoardCaller::Script { run_id, entry_id };
    let access = BoardAccess::resolve(run.state.storage.as_ref(), run_id, caller).await?;
    let request = BoardPostRequest {
        request_id: entry_id,
        destination: BoardDestination::Open {
            title: discussion.title,
        },
        body: discussion.body,
        addressed: Vec::new(),
        reply_to: None,
        answers: None,
    };
    access
        .publish(&run.state, request, discussion.followers)
        .await?
        .journal
        .ok_or_else(|| crate::workflow::internal("missing discussion journal entry"))
}

async fn take_request(
    run: &Run,
    entry_id: Uuid,
    request: &SpecialistRequest,
) -> Result<Result<WorkflowJournalRecord, String>, String> {
    let taken = run
        .state
        .storage
        .take_up_board_request(
            run.run_id,
            entry_id,
            request.post_id,
            request.member_id,
            // With independent ledgers, only the chosen route can tell
            // whether this particular job would spend a closing reserve.
            (run.winding_down && run.budget.per_route.is_empty())
                .then_some(crate::workflow::budget::WORKING_ALLOWANCE_SPENT),
        )
        .await
        .map_err(|error| error.to_string())?;
    Ok(taken.map_err(|refusal| match refusal {
        BoardRefusal::AlreadyAnswered => "This request already has its reply.".to_owned(),
        BoardRefusal::Closed => "The run has ended.".to_owned(),
        _ => "No such request is on this run's board.".to_owned(),
    }))
}

/// Let everyone looking at the board see that work on a request has begun.
/// The work goes ahead even where that could not be recorded.
pub(super) async fn work_started(
    state: &AppState,
    run_id: Uuid,
    request: Option<SpecialistRequest>,
) {
    let Some(SpecialistRequest { post_id, member_id }) = request else {
        return;
    };
    match state
        .storage
        .start_board_request(run_id, post_id, member_id)
        .await
    {
        Ok(true) => {
            let _ = state
                .broadcast
                .send(ServerEvent::WorkflowRunUpdated { run_id });
        }
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(%run_id, %post_id, %error, "could not record that a specialist's work began");
        }
    }
}

/// Post a reply. The outer error is the store's, the inner one the board's.
async fn settle_request(
    run: &Run,
    entry_id: Uuid,
    reply: &SpecialistReply,
) -> Result<Result<WorkflowJournalRecord, String>, String> {
    match publish_reply(run, entry_id, reply).await {
        Ok(entry) => Ok(Ok(entry)),
        Err(error) if error.status().is_server_error() => Err(error.message().to_owned()),
        Err(error) => Ok(Err(error.message().to_owned())),
    }
}

async fn publish_reply(
    run: &Run,
    entry_id: Uuid,
    reply: &SpecialistReply,
) -> Result<WorkflowJournalRecord, ApiError> {
    let run_id = run.run_id;
    let request = SpecialistRequest {
        post_id: reply.post_id,
        member_id: reply.member_id,
    };
    let (body, outcome, agent) = match reply.result.clone() {
        SpecialistResult::Answered {
            summary,
            findings,
            session_id,
            turn_id,
        } => (
            summary,
            SpecialistOutcome::Answered { findings },
            working_agent(run, request, session_id, turn_id).await?,
        ),
        SpecialistResult::Failed { reason } => (
            // People read this beside the agents, and it is also what
            // `failed_because` gives whoever looks at the request later.
            format!(
                "No answer came of this work, and it will not be tried again unless \
                 somebody asks for it again. What went wrong: {reason}"
            ),
            SpecialistOutcome::Failed,
            None,
        ),
    };
    let caller = BoardCaller::Specialist {
        run_id,
        entry_id,
        member_id: reply.member_id,
        agent,
    };
    BoardAccess::resolve(run.state.storage.as_ref(), run_id, caller)
        .await?
        .reply_as_specialist(
            &run.state,
            reply.discussion_id,
            reply.post_id,
            body,
            outcome,
        )
        .await?
        .journal
        .ok_or_else(|| crate::workflow::internal("missing specialist journal entry"))
}

/// The agent a script says did the work, where the session it gives is one
/// of this run's own. Anything else leaves the reply as the script's. A turn
/// is named only where it was taken for this request and is known to have
/// given the answer: another request can have had a turn of the same session.
async fn working_agent(
    run: &Run,
    request: SpecialistRequest,
    session_id: Option<String>,
    turn_id: Option<Uuid>,
) -> Result<Option<ActingAgent>, ApiError> {
    let Some(session_id) = session_id.and_then(|id| id.parse::<Uuid>().ok()) else {
        return Ok(None);
    };
    let store = run.state.storage.as_ref();
    let own = SessionOrigin::WorkflowWorker { run_id: run.run_id };
    let Some(session) = store
        .get_session(session_id)
        .await
        .map_err(crate::workflow::internal)?
        .filter(|session| session.origin == own)
    else {
        return Ok(None);
    };
    let journal = store
        .list_workflow_journal(run.run_id)
        .await
        .map_err(crate::workflow::internal)?;
    let turns: Vec<Uuid> = journal
        .iter()
        .filter(|entry| {
            entry.kind == "agent_call" && entry.request["specialist_request"] == json!(request)
        })
        .filter_map(|entry| entry.result.as_ref())
        .filter(|result| result["session_id"] == json!(session_id))
        .filter_map(|result| result["turn_id"].as_str()?.parse().ok())
        .collect();
    // A script that gives a copy of the session leaves out which turn it
    // was, and then only a single one can be told.
    let turn_id = match (turn_id, turns.as_slice()) {
        (Some(turn), turns) => turns.contains(&turn).then_some(turn),
        (None, [only]) => Some(*only),
        (None, _) => None,
    };
    Ok(Some(ActingAgent {
        agent_id: session.agent_id,
        session_id,
        turn_id,
    }))
}
