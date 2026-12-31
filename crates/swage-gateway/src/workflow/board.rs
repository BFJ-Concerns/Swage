//! Shared entry for the run page, workflow tools and journalled script
//! operations. Keep reads (directory, discussions, inbox, outcomes) apart
//! from changes in the run tools' operation grants. Neither path can
//! answer a hold, post a run event or act on an approval.

use std::collections::HashSet;

use swage_protocol::client::workflow::WorkflowRunEventSource;
use swage_protocol::client::workflow::board::{
    BoardDestination, BoardDirectory, BoardFindings, BoardFollowRequest, BoardMember, BoardPost,
    BoardPostRequest, BoardReceipt, BoardRole, BoardSetup, BoardTarget, WorkflowBoard,
};
use swage_storage::{
    ActingAgent, BoardPublication, BoardRefusal, NewBoardPost, SpecialistOutcome, WorkflowStore,
};
use uuid::Uuid;

use super::internal;
use crate::{
    config_change::RouteCaller,
    error::{ApiError, Json, Path},
    state::AppState,
    tool::{ToolDispatcher, workflow_definitions::BoardUse},
    websocket::ServerEvent,
};
use axum::extract::State;
use swage_core::secret_masking::mask_record_text;

mod delivery;
mod posting;

/// The refusal of a second answer from one member to one question.
pub(crate) const QUESTION_ANSWERED: &str = "Your part of this question has already been answered.";

/// The refusal of a post to a member that can no longer be sent any.
pub(crate) fn no_longer_available(address: &str) -> String {
    format!("{address} is no longer available on this board. Nothing was posted.")
}

/// An address as a person or a model writes it, with or without its `@`.
pub(crate) fn member_address(address: &str) -> &str {
    address.trim().trim_start_matches('@')
}

pub(super) fn opening_directory(
    run_id: Uuid,
    setup: BoardSetup,
    is_open: impl Fn(Uuid) -> bool,
) -> Result<BoardDirectory, String> {
    let mut members = vec![
        BoardMember {
            id: Uuid::new_v4(),
            address: "operator".into(),
            responsibility: "Person using Swage".into(),
            role: BoardRole::Operator,
            available: true,
            cannot_post: false,
        },
        BoardMember {
            id: Uuid::new_v4(),
            address: "script".into(),
            responsibility: "Workflow script".into(),
            role: BoardRole::Workflow,
            available: true,
            cannot_post: false,
        },
    ];
    let mut addresses: HashSet<_> = members.iter().map(|m| m.address.clone()).collect();
    let mut admit = |address: &str| {
        let address = member_address(address);
        if address.is_empty()
            || address.contains(char::is_whitespace)
            || !addresses.insert(address.to_ascii_lowercase())
        {
            return Err("Give each member a distinct address without spaces.".to_owned());
        }
        Ok(address.to_owned())
    };
    let mut workers = HashSet::new();
    for worker in setup.workers {
        let worker_id = worker.worker_id;
        if !is_open(worker_id) {
            return Err(format!("Worker {worker_id} is not open in this run."));
        }
        if !workers.insert(worker_id) {
            return Err(format!("Worker {worker_id} already has an address."));
        }
        members.push(BoardMember {
            id: Uuid::new_v4(),
            address: admit(&worker.address)?,
            responsibility: worker.responsibility,
            role: BoardRole::Worker { worker_id },
            available: true,
            cannot_post: false,
        });
    }
    for specialist in setup.specialists {
        members.push(BoardMember {
            id: Uuid::new_v4(),
            address: admit(&specialist.address)?,
            responsibility: specialist.responsibility,
            role: BoardRole::Specialist,
            available: true,
            cannot_post: false,
        });
    }
    Ok(BoardDirectory {
        run_id,
        addressed_turns: setup.addressed_turns,
        members,
    })
}

/// Supplied by the gateway after checking the operation's grant. A session
/// acting for the person keeps its own attribution. A worker takes both
/// ids from its admitted call, never from tool arguments or its agent name.
pub enum BoardCaller {
    Operator,
    ForOperator(ActingAgent),
    Worker {
        run_id: Uuid,
        worker_id: Uuid,
        agent: ActingAgent,
    },
    Script {
        run_id: Uuid,
        entry_id: Uuid,
    },
    /// The script posting what one of its specialists came to, with the
    /// agent of this run that did the work, where the script names one.
    Specialist {
        run_id: Uuid,
        entry_id: Uuid,
        member_id: Uuid,
        agent: Option<ActingAgent>,
    },
}

/// Resolve once per operation. Add participant operations here. Use the
/// member for inbox ownership and the caller for the audit record. A write
/// must recheck liveness and take its follower snapshot in the transaction.
pub struct BoardAccess {
    directory: BoardDirectory,
    member_id: Uuid,
    caller: BoardCaller,
}

impl BoardAccess {
    pub async fn resolve(
        store: &dyn WorkflowStore,
        run_id: Uuid,
        caller: BoardCaller,
    ) -> Result<Self, ApiError> {
        let unavailable = || ApiError::not_found("workflow board", run_id);
        let directory = store
            .workflow_board(run_id)
            .await
            .map_err(internal)?
            .ok_or_else(unavailable)?;
        let member_id = directory
            .members
            .iter()
            .find(|member| match (&caller, &member.role) {
                (BoardCaller::Operator | BoardCaller::ForOperator(_), BoardRole::Operator) => true,
                (BoardCaller::Script { run_id: own, .. }, BoardRole::Workflow) => *own == run_id,
                (
                    BoardCaller::Worker {
                        run_id: own,
                        worker_id,
                        ..
                    },
                    BoardRole::Worker { worker_id: id },
                ) => *own == run_id && worker_id == id,
                (
                    BoardCaller::Specialist {
                        run_id: own,
                        member_id,
                        ..
                    },
                    BoardRole::Specialist,
                ) => *own == run_id && *member_id == member.id,
                _ => false,
            })
            .ok_or_else(unavailable)?
            .id;
        Ok(Self {
            directory,
            member_id,
            caller,
        })
    }

    pub fn directory(&self) -> &BoardDirectory {
        &self.directory
    }

    pub fn member_id(&self) -> Uuid {
        self.member_id
    }

    async fn source(&self, state: &AppState) -> Result<WorkflowRunEventSource, ApiError> {
        let (surface, agent) = match &self.caller {
            BoardCaller::Operator => ("operator", None),
            BoardCaller::Script { .. } | BoardCaller::Specialist { agent: None, .. } => {
                ("script", None)
            }
            BoardCaller::ForOperator(agent)
            | BoardCaller::Worker { agent, .. }
            | BoardCaller::Specialist {
                agent: Some(agent), ..
            } => ("agent", Some(agent)),
        };
        let agent_display_name = if let Some(agent) = agent {
            let session = state
                .storage
                .get_session(agent.session_id)
                .await
                .map_err(internal)?
                .ok_or_else(|| ApiError::not_found("conversation", agent.session_id))?;
            Some(
                super::session_agent_display_name(
                    state.storage.as_ref(),
                    &agent.agent_id,
                    session.topic_id,
                )
                .await
                .map_err(internal)?,
            )
        } else {
            None
        };
        Ok(WorkflowRunEventSource {
            surface: surface.into(),
            session_id: agent.map(|a| a.session_id),
            turn_id: agent.and_then(|a| a.turn_id),
            agent_id: agent.map(|a| a.agent_id.clone()),
            agent_display_name,
        })
    }

    pub async fn snapshot(&self, state: &AppState) -> Result<WorkflowBoard, ApiError> {
        let mut board = state
            .storage
            .board_snapshot_for(self.directory.run_id, Some(self.member_id))
            .await
            .map_err(internal)?;
        present(&mut board, state).await;
        Ok(board)
    }

    /// Set which of these members could not post now, for whoever is about
    /// to be told what became of a question.
    pub async fn directory_now(&self, state: &AppState) -> BoardDirectory {
        let mut directory = self.directory.clone();
        posting::mark_who_cannot_post(state, &mut directory).await;
        let secrets = state.storage.registered_secret_values().current();
        mask_members(&mut directory, &secrets);
        directory
    }

    pub async fn send(
        &self,
        state: &AppState,
        request: BoardPostRequest,
        followers: Vec<String>,
    ) -> Result<BoardReceipt, ApiError> {
        Ok(self.publish(state, request, followers).await?.receipt)
    }

    pub(super) async fn publish(
        &self,
        state: &AppState,
        mut request: BoardPostRequest,
        followers: Vec<String>,
    ) -> Result<BoardPublication, ApiError> {
        let journal_entry_id = match self.caller {
            BoardCaller::Script { entry_id, .. } => {
                request.request_id = entry_id;
                Some(entry_id)
            }
            _ if !followers.is_empty() => {
                return Err(ApiError::forbidden(
                    "Only the workflow can enrol followers.",
                ));
            }
            _ => None,
        };
        if request.body.trim().is_empty() {
            return Err(ApiError::validation(
                "Write a post before sending it.".into(),
            ));
        }
        if let BoardDestination::Open { title } = &request.destination
            && title.trim().is_empty()
        {
            return Err(ApiError::validation("Give the discussion a title.".into()));
        }
        let run_id = self.directory.run_id;
        let post = NewBoardPost {
            run_id,
            journal_entry_id,
            author_id: self.member_id,
            source: self.source(state).await?,
            request,
        };
        let followers = followers
            .iter()
            .map(|a| member_address(a).to_owned())
            .collect();
        let publication = state
            .storage
            .send_board_post(post, followers)
            .await
            .map_err(internal)?
            .map_err(|error| refusal(run_id, error))?;
        Ok(self.published(state, publication).await)
    }

    /// Post a specialist's reply under the request it was asked for. It goes
    /// out as any reply does, and to whoever asked.
    pub(super) async fn reply_as_specialist(
        &self,
        state: &AppState,
        discussion_id: Uuid,
        request: Uuid,
        body: String,
        outcome: SpecialistOutcome,
    ) -> Result<BoardPublication, ApiError> {
        let BoardCaller::Specialist { entry_id, .. } = self.caller else {
            return Err(internal("only a specialist replies to a request for work"));
        };
        let run_id = self.directory.run_id;
        let post = NewBoardPost {
            run_id,
            journal_entry_id: Some(entry_id),
            author_id: self.member_id,
            source: self.source(state).await?,
            request: BoardPostRequest {
                request_id: entry_id,
                destination: BoardDestination::Discussion { discussion_id },
                body,
                addressed: Vec::new(),
                reply_to: Some(request),
                answers: matches!(outcome, SpecialistOutcome::Answered { .. }).then_some(request),
            },
        };
        let publication = state
            .storage
            .reply_as_specialist(post, outcome)
            .await
            .map_err(internal)?
            .map_err(|error| refusal(run_id, error))?;
        Ok(self.published(state, publication).await)
    }

    /// Tell everyone looking of a post the store has taken, and wake the run
    /// where the post gives it something to do.
    async fn published(
        &self,
        state: &AppState,
        mut publication: BoardPublication,
    ) -> BoardPublication {
        let run_id = self.directory.run_id;
        let receipt = &mut publication.receipt;
        if !receipt.already_sent {
            let _ = state
                .broadcast
                .send(ServerEvent::WorkflowRunUpdated { run_id });
        }
        if publication.wake_provisioned {
            super::resumption::resume_owed_workflow_runs(state).await;
        }
        let secrets = state.storage.registered_secret_values().current();
        mask_post(&mut receipt.post, &secrets);
        for address in &mut receipt.goes_to {
            mask_record_text(address, &secrets);
        }
        publication
    }

    /// What a specialist found, for any member: only a post in a discussion
    /// has findings, and every member may read those.
    pub async fn findings(
        &self,
        state: &AppState,
        post_id: Uuid,
    ) -> Result<Option<String>, ApiError> {
        state
            .storage
            .board_findings(self.directory.run_id, post_id)
            .await
            .map_err(internal)
    }

    pub async fn follow(
        &self,
        state: &AppState,
        discussion_id: Uuid,
        following: bool,
    ) -> Result<WorkflowBoard, ApiError> {
        let run_id = self.directory.run_id;
        let choice = BoardFollowRequest {
            discussion_id,
            following,
        };
        let mut board = state
            .storage
            .set_board_following(run_id, self.member_id, choice, self.source(state).await?)
            .await
            .map_err(internal)?
            .map_err(|error| refusal(run_id, error))?;
        let _ = state
            .broadcast
            .send(ServerEvent::WorkflowRunUpdated { run_id });
        present(&mut board, state).await;
        Ok(board)
    }
}

fn refusal(run_id: Uuid, error: BoardRefusal) -> ApiError {
    match error {
        BoardRefusal::Closed => {
            ApiError::conflict("This run has ended. Its discussions are read-only.".into())
        }
        BoardRefusal::SendIdUsed => ApiError::validation("Send id already used.".into()),
        BoardRefusal::Missing => ApiError::not_found("discussion or post on workflow run", run_id),
        BoardRefusal::UnknownFollower(index) => {
            ApiError::validation(format!("Follower {index} is not an available member."))
        }
        BoardRefusal::UnavailableRecipient(recipient) => {
            ApiError::validation(no_longer_available(&recipient))
        }
        BoardRefusal::InvalidTarget(reason) => ApiError::validation(reason.into()),
        BoardRefusal::AlreadyAnswered => ApiError::conflict(QUESTION_ANSWERED.into()),
    }
}

fn mask_post(post: &mut BoardPost, secrets: &[String]) {
    mask_record_text(&mut post.post.body, secrets);
    if let BoardDestination::Open { title } = &mut post.post.destination {
        mask_record_text(title, secrets);
    }
    if let Some(name) = &mut post.source.agent_display_name {
        mask_record_text(name, secrets);
    }
    for target in &mut post.post.addressed {
        if let BoardTarget::Specialist { task, .. } = target {
            mask_record_text(task, secrets);
        }
    }
}

/// A board as a member reads it: masked, with who could not post now.
async fn present(board: &mut WorkflowBoard, state: &AppState) {
    if !board.ended {
        posting::mark_who_cannot_post(state, &mut board.directory).await;
    }
    mask_board(board, state);
}

fn mask_members(directory: &mut BoardDirectory, secrets: &[String]) {
    for member in &mut directory.members {
        mask_record_text(&mut member.address, secrets);
        mask_record_text(&mut member.responsibility, secrets);
    }
}

pub(super) fn mask_board(board: &mut WorkflowBoard, state: &AppState) {
    let secrets = state.storage.registered_secret_values().current();
    if secrets.is_empty() {
        return;
    }
    mask_members(&mut board.directory, &secrets);
    for post in &mut board.posts {
        mask_post(post, &secrets)
    }
}

pub(crate) async fn board_worker(
    state: &AppState,
    session_id: Uuid,
) -> Result<Option<(Uuid, Uuid)>, ApiError> {
    state
        .storage
        .board_worker(session_id)
        .await
        .map_err(internal)
}

// Tool calls go through BoardCaller and their own grants. The HTTP paths
// only serve a person signed in to the run page.
async fn operator(
    state: &AppState,
    caller: RouteCaller,
    id: Uuid,
) -> Result<BoardAccess, ApiError> {
    if caller.agent().is_some() {
        return Err(ApiError::forbidden("This board requires a participant."));
    }
    BoardAccess::resolve(state.storage.as_ref(), id, BoardCaller::Operator).await
}

pub(crate) async fn get_board(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
) -> Result<Json<WorkflowBoard>, ApiError> {
    operator(&state, caller, id)
        .await?
        .snapshot(&state)
        .await
        .map(Json)
}
pub(crate) async fn post_board(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
    Json(request): Json<BoardPostRequest>,
) -> Result<Json<BoardReceipt>, ApiError> {
    operator(&state, caller, id)
        .await?
        .send(&state, request, vec![])
        .await
        .map(Json)
}
pub(crate) async fn get_findings(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path((id, post_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<BoardFindings>, ApiError> {
    let body = operator(&state, caller, id)
        .await?
        .findings(&state, post_id)
        .await?
        .ok_or_else(|| ApiError::not_found("findings of post", post_id))?;
    Ok(Json(BoardFindings {
        run_id: id,
        post_id,
        body,
    }))
}
pub(crate) async fn follow_discussion(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
    Json(choice): Json<BoardFollowRequest>,
) -> Result<Json<WorkflowBoard>, ApiError> {
    operator(&state, caller, id)
        .await?
        .follow(&state, choice.discussion_id, choice.following)
        .await
        .map(Json)
}

/// Board mail belongs to the attempt that can receive it. A fallback has
/// its own dispatcher, even when it reuses the original task.
pub(crate) async fn board_posts(
    state: &AppState,
    session_id: Uuid,
    dispatcher: Option<&ToolDispatcher>,
) -> Result<delivery::WorkerPosts, swage_core::GatewayError> {
    let Some((run_id, worker_id)) = state.storage.board_worker(session_id).await? else {
        return Ok(delivery::WorkerPosts::default());
    };
    let Some(directory) = state.storage.workflow_board(run_id).await? else {
        return Ok(delivery::WorkerPosts::default());
    };
    let Some(me_id) = directory.members.iter().find_map(|m| {
        matches!(m.role, BoardRole::Worker { worker_id: id } if id == worker_id).then_some(m.id)
    }) else {
        return Ok(delivery::WorkerPosts::default());
    };
    let mut board = state
        .storage
        .board_snapshot_for(run_id, Some(me_id))
        .await?;
    mask_board(&mut board, state);
    let Some(me) = board.directory.members.iter().find(|m| m.id == me_id) else {
        return Ok(delivery::WorkerPosts::default());
    };
    let earlier = state.storage.board_prefixes(run_id, me.id).await?;
    Ok(delivery::worker_posts(
        &board,
        me,
        &earlier,
        dispatcher.is_some_and(|d| d.offers_key(BoardUse::Read.name())),
        dispatcher.is_some_and(|d| d.offers_key(BoardUse::TakePart.name())),
    ))
}
