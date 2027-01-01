//! A settled command replays without touching membership or followers.
//! Each action commits its result in the same transaction as the board write.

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
use crate::workflow::host::BoardAction;
use crate::workflow::journal::journal_entry_at;

pub(super) async fn execute(
    run: &Run,
    action: BoardAction,
    cancellation: CancellationToken,
) -> Outcome<Result<Value, String>> {
    // Admission is the boundary. Drain a queued call after Stop without
    // opening anything. Once admitted, finish recording the outcome.
    if cancellation.is_cancelled() {
        return Outcome::Direct(Err("WorkflowCancelledError: workflow stopped".into()));
    }
    let seq = run.next_seq();
    let request = json!(action);
    let hash = journal_args_hash(&request);
    let existing = journal_entry_at(&run.replay, seq);
    if existing.is_some_and(|entry| entry.kind != "board" || entry.args_hash != hash) {
        return Outcome::Direct(Err("NondeterministicReplayError".into()));
    }
    run.take_seq();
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
        Some(entry) => entry.id,
        None => match run
            .state
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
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
            })
            .await
        {
            Ok(intent) => intent.id,
            Err(error) => return Outcome::Direct(Err(error.to_string())),
        },
    };

    let opened = match action {
        BoardAction::Open { setup } => open_board(run, entry_id, setup).await,
        BoardAction::OpenDiscussion(discussion) => open_discussion(run, entry_id, discussion)
            .await
            .map_err(|error| error.to_string()),
        BoardAction::TakeRequest(request) => take_request(run, entry_id, request).await,
        BoardAction::OutstandingRequests => run
            .state
            .storage
            .outstanding_board_requests(run.run_id, entry_id)
            .await
            .map_err(|error| error.to_string()),
        BoardAction::SettleRequest(reply) => settle_request(run, entry_id, reply)
            .await
            .map_err(|error| error.to_string()),
    };
    let result = match opened {
        Ok(entry) => {
            run.state.broadcast_terminal_workflow_entry(&entry);
            entry.result.ok_or_else(|| "missing board result".into())
        }
        Err(message) => run
            .state
            .fail_workflow_journal_entry(entry_id, &message)
            .await
            .map_err(|error| error.to_string())
            .and(Err(message)),
    };
    Outcome::Ordered(seq, result)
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
    request: SpecialistRequest,
) -> Result<WorkflowJournalRecord, String> {
    run.state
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
        .map_err(|error| error.to_string())?
        .map_err(|refusal| match refusal {
            BoardRefusal::AlreadyAnswered => "This request already has its reply.".to_owned(),
            BoardRefusal::Closed => "The run has ended.".to_owned(),
            _ => "No such request is on this run's board.".to_owned(),
        })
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

async fn settle_request(
    run: &Run,
    entry_id: Uuid,
    reply: SpecialistReply,
) -> Result<WorkflowJournalRecord, ApiError> {
    let run_id = run.run_id;
    let (body, outcome, session_id) = match reply.result {
        SpecialistResult::Answered {
            summary,
            findings,
            session_id,
        } => (
            summary,
            SpecialistOutcome::Answered { findings },
            session_id,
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
        agent: working_agent(run, session_id).await?,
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
/// of this run's own. Anything else leaves the reply as the script's.
async fn working_agent(
    run: &Run,
    session_id: Option<String>,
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
    let turn_id = store
        .list_workflow_journal(run.run_id)
        .await
        .map_err(crate::workflow::internal)?
        .iter()
        .rev()
        .filter(|entry| entry.kind == "agent_call")
        .filter_map(|entry| entry.result.as_ref())
        .find(|result| result["session_id"] == json!(session_id))
        .and_then(|result| result["turn_id"].as_str()?.parse().ok());
    Ok(Some(ActingAgent {
        agent_id: session.agent_id,
        session_id,
        turn_id,
    }))
}
