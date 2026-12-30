//! Shared entry for the run page, workflow tools and journalled script
//! operations. Keep reads (directory, discussions, inbox, outcomes) apart
//! from changes in the run tools' operation grants. Neither path can
//! answer a hold, post a run event or act on an approval.

use std::collections::HashSet;

use swage_protocol::client::workflow::WorkflowRunEventSource;
use swage_protocol::client::workflow::board::{
    BoardDirectory, BoardMember, BoardPostRequest, BoardRole, BoardSetup,
};
use swage_storage::{ActingAgent, NewBoardPost, WorkflowStore};
use uuid::Uuid;

use super::internal;
use crate::error::ApiError;

mod delivery;
pub use delivery::{WorkerAvailability, WorkerDelivery};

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
        },
        BoardMember {
            id: Uuid::new_v4(),
            address: "script".into(),
            responsibility: "Workflow script".into(),
            role: BoardRole::Workflow,
        },
    ];
    let mut addresses: HashSet<_> = members.iter().map(|m| m.address.clone()).collect();
    let mut workers = HashSet::new();
    for worker in setup.workers {
        let worker_id = worker.worker_id;
        if !is_open(worker_id) {
            return Err(format!("Worker {worker_id} is not open in this run."));
        }
        if !workers.insert(worker_id) {
            return Err(format!("Worker {worker_id} already has an address."));
        }
        let address = worker.address.trim().trim_start_matches('@');
        if address.is_empty()
            || address.contains(char::is_whitespace)
            || !addresses.insert(address.to_ascii_lowercase())
        {
            return Err("Give each member a distinct address without spaces.".into());
        }
        members.push(BoardMember {
            id: Uuid::new_v4(),
            address: address.into(),
            responsibility: worker.responsibility,
            role: BoardRole::Worker { worker_id },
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

    /// Input to the store's single send transaction for public posts,
    /// private questions and answers. Text alone never selects an address.
    pub fn prepare_post(self, mut request: BoardPostRequest) -> NewBoardPost {
        let (surface, agent) = match self.caller {
            BoardCaller::Operator => ("operator", None),
            BoardCaller::ForOperator(agent) | BoardCaller::Worker { agent, .. } => {
                ("agent", Some(agent))
            }
            BoardCaller::Script { entry_id, .. } => {
                request.request_id = entry_id;
                ("script", None)
            }
        };
        NewBoardPost {
            run_id: self.directory.run_id,
            author_id: self.member_id,
            source: WorkflowRunEventSource {
                surface: surface.into(),
                session_id: agent.as_ref().map(|a| a.session_id),
                turn_id: agent.as_ref().and_then(|a| a.turn_id),
                agent_id: agent.map(|a| a.agent_id),
                agent_display_name: None,
            },
            request,
        }
    }
}
