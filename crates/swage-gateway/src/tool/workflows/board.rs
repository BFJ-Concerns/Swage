//! A grant selects the identity to use. The run supplies membership and
//! owns the transaction that checks the destination and snapshots followers.

mod reading;

use sha2::{Digest, Sha512};
use swage_protocol::client::{
    error::ErrorCode,
    workflow::board::{BoardDestination, BoardPostRequest},
};
use swage_tool::operation;
use uuid::Uuid;

use super::{
    AppState, BoardUse, ToolContext, ToolError, Value, WORKFLOW_CONTROL, WORKFLOW_INSPECT, failed,
    id, invalid, json,
};
use crate::{
    config_change::AgentCaller,
    error::ApiError,
    tool::{configuration_call_error, workflow_definitions as text},
    workflow::{self, BoardAccess, BoardCaller},
};

pub(super) fn usage(grant: &str) -> Option<BoardUse> {
    BoardUse::ALL.into_iter().find(|b| b.name() == grant)
}

fn tool(usage: BoardUse) -> &'static str {
    match usage {
        BoardUse::Read | BoardUse::ReadForPerson => WORKFLOW_INSPECT,
        BoardUse::TakePart | BoardUse::TakePartForPerson => WORKFLOW_CONTROL,
    }
}

fn missing(usage: BoardUse, ctx: &dyn ToolContext) -> ToolError {
    let read = match usage {
        BoardUse::Read | BoardUse::TakePart => BoardUse::Read,
        BoardUse::ReadForPerson | BoardUse::TakePartForPerson => BoardUse::ReadForPerson,
    };
    let hint = if usage == read || super::offers(ctx, read.name()) {
        text::NOT_ON_THIS_BOARD_CAN_READ
    } else {
        ""
    };
    invalid(tool(usage), format!("{}{hint}", text::NOT_ON_THIS_BOARD))
}

pub(super) struct Call<'a> {
    usage: BoardUse,
    run: Option<Uuid>,
    request: Request<'a>,
}

enum Request<'a> {
    Read {
        discussion: Option<Uuid>,
        after: Option<u64>,
    },
    Post {
        id: Uuid,
        discussion: Option<Uuid>,
    },
    Send {
        send_id: &'a str,
        destination: BoardDestination,
        body: &'a str,
        reply_to: Option<Uuid>,
    },
    Follow {
        discussion: Uuid,
        following: bool,
    },
}

fn request_id(session: Uuid, send_id: &str) -> Uuid {
    let digest = Sha512::new()
        .chain_update(session.as_bytes())
        .chain_update(send_id.as_bytes())
        .finalize();
    Uuid::from_bytes(digest[..16].try_into().expect("SHA-512 supplies 16 bytes"))
}

impl<'a> Call<'a> {
    pub(super) fn parse(usage: BoardUse, p: &'a Value) -> Result<Self, ToolError> {
        let name = tool(usage);
        let value_id = |field: &str| id(&p[field], name, field);
        let optional_id = |field: &str| p.get(field).map(|_| value_id(field)).transpose();
        let run = if matches!(usage, BoardUse::ReadForPerson | BoardUse::TakePartForPerson) {
            Some(value_id("run_id")?)
        } else {
            optional_id("run_id")?
        };
        let only = |fields: &[&str]| {
            if p.as_object().is_some_and(|obj| {
                obj.iter().all(|(key, value)| {
                    matches!(key.as_str(), "run_id" | "for_person")
                        // A board read already targets one run. The topic
                        // hint neither selects a board nor grants access.
                        || (name == WORKFLOW_INSPECT && key == "page")
                        || (name == WORKFLOW_INSPECT && key == "any_topic" && value.is_boolean())
                        || fields.contains(&key.as_str())
                })
            }) {
                Ok(())
            } else {
                Err(operation::invalid(name))
            }
        };
        let string = |field: &str| p[field].as_str().filter(|s| !s.trim().is_empty());
        let request = if name == WORKFLOW_INSPECT {
            if let Some(post) = optional_id("post_id")? {
                only(&["view", "post_id", "discussion_id"])?;
                Request::Post {
                    id: post,
                    discussion: optional_id("discussion_id")?,
                }
            } else {
                only(&["view", "discussion_id", "after_post_seq"])?;
                Request::Read {
                    discussion: optional_id("discussion_id")?,
                    after: p
                        .get("after_post_seq")
                        .map(|v| v.as_u64().ok_or_else(|| operation::invalid(name)))
                        .transpose()?,
                }
            }
        } else {
            match p["action"].as_str() {
                Some("discussion_open" | "discussion_reply") => {
                    let send_id =
                        string("send_id").ok_or_else(|| invalid(name, text::SEND_ID_IS_MISSING))?;
                    let body = string("body").ok_or_else(|| operation::invalid(name))?;
                    let destination = if p["action"] == "discussion_open" {
                        only(&["action", "title", "body", "send_id"])?;
                        BoardDestination::Open {
                            title: string("title")
                                .ok_or_else(|| operation::invalid(name))?
                                .to_owned(),
                        }
                    } else {
                        only(&["action", "discussion_id", "reply_to", "body", "send_id"])?;
                        BoardDestination::Discussion {
                            discussion_id: value_id("discussion_id")?,
                        }
                    };
                    Request::Send {
                        send_id,
                        destination,
                        body,
                        reply_to: optional_id("reply_to")?,
                    }
                }
                Some("discussion_follow" | "discussion_leave") => {
                    only(&["action", "discussion_id"])?;
                    Request::Follow {
                        discussion: value_id("discussion_id")?,
                        following: p["action"] == "discussion_follow",
                    }
                }
                _ => return Err(operation::invalid(name)),
            }
        };
        Ok(Self {
            usage,
            run,
            request,
        })
    }

    async fn access(
        &self,
        state: &AppState,
        ctx: &dyn ToolContext,
    ) -> Result<(BoardAccess, Uuid), ToolError> {
        let name = tool(self.usage);
        let caller = AgentCaller::from_tool(self.usage.name(), ctx)?;
        let session = caller.session_id;
        let agent = caller.acting();
        let error = |e| configuration_call_error(name, e);
        let (run, who, absent) = match self.usage {
            BoardUse::ReadForPerson | BoardUse::TakePartForPerson => {
                let run = self.run.expect("checked person target");
                let record = state
                    .storage
                    .get_workflow_run(run)
                    .await
                    .map_err(|e| failed(name, e))?
                    .ok_or_else(|| invalid(name, text::RUN_HAS_NO_BOARD))?;
                // The starting conversation may discuss its own run. Its
                // workers still use their own membership. Decisions and
                // events go through the separate stand-in checks.
                if record.dispatching_session_id != Some(session) {
                    crate::stand_in::refuse_own_run(state, &caller.into(), &record)
                        .await
                        .map_err(error)?;
                }
                (run, BoardCaller::ForOperator(agent), text::RUN_HAS_NO_BOARD)
            }
            BoardUse::Read | BoardUse::TakePart => {
                let (run_id, worker_id) = workflow::board_worker(state, agent.session_id)
                    .await
                    .map_err(error)?
                    .filter(|(run, _)| self.run.is_none_or(|given| given == *run))
                    .ok_or_else(|| invalid(name, text::NOT_ON_A_BOARD))?;
                (
                    run_id,
                    BoardCaller::Worker {
                        run_id,
                        worker_id,
                        agent,
                    },
                    text::NOT_ON_A_BOARD,
                )
            }
        };
        let access = BoardAccess::resolve(state.storage.as_ref(), run, who)
            .await
            .map_err(|e| {
                if e.code() == ErrorCode::NotFound {
                    invalid(name, absent)
                } else {
                    error(e)
                }
            })?;
        Ok((access, session))
    }

    pub(super) async fn execute(
        self,
        state: &AppState,
        ctx: &dyn ToolContext,
    ) -> Result<Value, ToolError> {
        let (access, session) = self.access(state, ctx).await?;
        let run_id = access.directory().run_id;
        let missing = || missing(self.usage, ctx);
        let error = |e: ApiError| match e.code() {
            ErrorCode::NotFound => missing(),
            ErrorCode::Conflict => invalid(WORKFLOW_CONTROL, text::BOARD_HAS_CLOSED),
            ErrorCode::ValidationError if e.message() == "Send id already used." => {
                invalid(WORKFLOW_CONTROL, text::SEND_ID_USED_FOR_ANOTHER_POST)
            }
            _ => configuration_call_error(tool(self.usage), e),
        };
        match self.request {
            Request::Send {
                send_id,
                destination,
                body,
                reply_to,
            } => {
                let request = BoardPostRequest {
                    request_id: request_id(session, send_id),
                    destination,
                    body: body.to_owned(),
                    reply_to,
                    addressed: Vec::new(),
                    answers: None,
                };
                let receipt = access
                    .send(state, request, Vec::new())
                    .await
                    .map_err(error)?;
                let post = &receipt.post;
                let discussion_id = reading::discussion(post).expect("public send");
                Ok(json!({
                    "run_id": run_id, "discussion_id": discussion_id, "post_id": post.id, "seq": post.seq,
                    "following": receipt.following, "goes_to": receipt.goes_to, "already_sent": receipt.already_sent,
                }))
            }
            Request::Follow {
                discussion,
                following,
            } => {
                let board = access
                    .follow(state, discussion, following)
                    .await
                    .map_err(error)?;
                let following = board
                    .followers
                    .iter()
                    .any(|f| f.discussion_id == discussion && f.member_id == access.member_id());
                Ok(json!({"run_id":run_id, "discussion_id":discussion, "following":following}))
            }
            Request::Read { discussion, after } => {
                let board = access.snapshot(state).await.map_err(error)?;
                reading::read(&board, access.member_id(), discussion, after).ok_or_else(missing)
            }
            Request::Post { id, discussion } => {
                let board = access.snapshot(state).await.map_err(error)?;
                reading::post(&board, id, discussion).ok_or_else(missing)
            }
        }
    }
}

/// Reject an impossible identity before asking, and check it again when
/// the approved call executes. A retry can still succeed on a closed board.
pub(super) async fn preflight(
    state: &AppState,
    usage: BoardUse,
    p: &Value,
    ctx: &dyn ToolContext,
) -> Result<(), ToolError> {
    let call = Call::parse(usage, p)?;
    let (access, session) = call.access(state, ctx).await?;
    if tool(usage) == WORKFLOW_INSPECT {
        return Ok(());
    }
    let board = access
        .snapshot(state)
        .await
        .map_err(|e| configuration_call_error(WORKFLOW_CONTROL, e))?;
    // The store alone compares contents, including text masked in a snapshot.
    if let Request::Send { send_id, .. } = &call.request {
        let key = request_id(session, send_id);
        if board
            .posts
            .iter()
            .any(|post| post.author_id == access.member_id() && post.post.request_id == key)
        {
            return Ok(());
        }
    }
    if board.ended {
        return Err(invalid(WORKFLOW_CONTROL, text::BOARD_HAS_CLOSED));
    }
    let (discussion, reply_to) = match call.request {
        Request::Follow { discussion, .. } => (discussion, None),
        Request::Send {
            destination: BoardDestination::Discussion { discussion_id },
            reply_to,
            ..
        } => (discussion_id, reply_to),
        _ => return Ok(()),
    };
    let on_discussion = |id| {
        board
            .posts
            .iter()
            .any(|p| p.id == id && reading::discussion(p) == Some(discussion))
    };
    if !on_discussion(discussion) || reply_to.is_some_and(|id| !on_discussion(id)) {
        return Err(missing(usage, ctx));
    }
    Ok(())
}

pub(super) async fn approval_note(state: &AppState, p: &Value) -> Option<String> {
    let run = state
        .storage
        .get_workflow_run(id(&p["run_id"], WORKFLOW_CONTROL, "run_id").ok()?)
        .await
        .ok()??;
    let name = workflow::RunName::of(state, &run);
    let act = match p["action"].as_str()? {
        "discussion_open" => "Open a public discussion in your name",
        "discussion_reply" => "Post a public reply in your name",
        "discussion_follow" => "Start sending you updates from this discussion",
        "discussion_leave" => "Stop sending you updates from this discussion",
        _ => return None,
    };
    Some(format!("{act} on the board of “{name}” ({}).", run.id))
}
