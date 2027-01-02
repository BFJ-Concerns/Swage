//! A grant selects the identity to use. The run supplies membership and
//! owns the transaction that checks the destination and snapshots followers.

mod reading;

use sha2::{Digest, Sha512};
use swage_core::secret_masking::mask_record_text;
use swage_protocol::client::{
    error::ErrorCode,
    workflow::board::{
        BoardDestination, BoardDirectory, BoardMember, BoardPost, BoardPostRequest, BoardRole,
        BoardTarget, WorkflowBoard,
    },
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
    workflow::{self, BoardAccess, BoardCaller, member_address},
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
    Messages {
        after: Option<u64>,
    },
    Send {
        send_id: &'a str,
        destination: Destination,
        body: &'a str,
        reply_to: Option<Uuid>,
        named: Named<'a>,
    },
    Follow {
        discussion: Uuid,
        following: bool,
    },
}

/// The members a send names, each by an address.
#[derive(Default)]
struct Named<'a> {
    mention: Vec<&'a str>,
    ask: Vec<&'a str>,
    /// Specialists, each with the work this post asks it to start.
    work: Vec<(&'a str, &'a str)>,
}

enum Destination {
    Board(BoardDestination),
    /// Where the question named by `reply_to` was asked: its discussion, or
    /// privately back to whoever asked it.
    Answer,
}

/// The member an address names, however the caller cased it and with or
/// without an `@`. A member that has left still resolves, so that a repeat of
/// an earlier send finds the post it made.
fn addressee(directory: &BoardDirectory, address: &str) -> Option<Uuid> {
    let address = member_address(address);
    directory
        .members
        .iter()
        .find(|m| takes_mail(m) && m.address.eq_ignore_ascii_case(address))
        .map(|m| m.id)
}

fn takes_mail(member: &BoardMember) -> bool {
    matches!(member.role, BoardRole::Operator | BoardRole::Worker { .. })
}

fn is_specialist(member: &BoardMember) -> bool {
    matches!(member.role, BoardRole::Specialist)
}

fn request_id(session: Uuid, send_id: &str) -> Uuid {
    let digest = Sha512::new()
        .chain_update(session.as_bytes())
        .chain_update(send_id.as_bytes())
        .finalize();
    Uuid::from_bytes(digest[..16].try_into().expect("SHA-512 supplies 16 bytes"))
}

/// Whether `member` has sent a post by this send id from this conversation.
fn already_sent(board: &WorkflowBoard, member: Uuid, session: Uuid, send_id: &str) -> bool {
    let key = request_id(session, send_id);
    board
        .posts
        .iter()
        .any(|post| post.author_id == member && post.post.request_id == key)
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
        let addresses = |field: &str| -> Option<Vec<&'a str>> {
            let Some(given) = p.get(field) else {
                return Some(vec![]);
            };
            given
                .as_array()?
                .iter()
                .map(|v| v.as_str().filter(|s| !member_address(s).is_empty()))
                .collect()
        };
        let addresses = |field: &str| addresses(field).ok_or_else(|| operation::invalid(name));
        let work = || -> Option<Vec<(&'a str, &'a str)>> {
            let Some(given) = p.get("request_work") else {
                return Some(vec![]);
            };
            given
                .as_array()?
                .iter()
                .map(|request| {
                    let field = |key: &str| request[key].as_str().filter(|s| !s.trim().is_empty());
                    let known = request
                        .as_object()?
                        .keys()
                        .all(|key| matches!(key.as_str(), "to" | "task"));
                    known.then_some((field("to")?, field("task")?))
                })
                .collect()
        };
        let named = || {
            Ok::<_, ToolError>(Named {
                mention: addresses("mention")?,
                ask: addresses("ask")?,
                work: work().ok_or_else(|| operation::invalid(name))?,
            })
        };
        let after = || {
            p.get("after_post_seq")
                .map(|v| v.as_u64().ok_or_else(|| operation::invalid(name)))
                .transpose()
        };
        let request = if name == WORKFLOW_INSPECT {
            if let Some(post) = optional_id("post_id")? {
                only(&["view", "post_id", "discussion_id"])?;
                Request::Post {
                    id: post,
                    discussion: optional_id("discussion_id")?,
                }
            } else if p["view"] == "messages" {
                only(&["view", "after_post_seq"])?;
                Request::Messages { after: after()? }
            } else {
                only(&["view", "discussion_id", "after_post_seq"])?;
                Request::Read {
                    discussion: optional_id("discussion_id")?,
                    after: after()?,
                }
            }
        } else {
            match p["action"].as_str() {
                Some(
                    action @ ("discussion_open" | "discussion_reply" | "message_member"
                    | "answer_member"),
                ) => {
                    let send_id =
                        string("send_id").ok_or_else(|| invalid(name, text::SEND_ID_IS_MISSING))?;
                    let body = string("body").ok_or_else(|| operation::invalid(name))?;
                    let mut names = Named::default();
                    let destination = match action {
                        "discussion_open" => {
                            only(&[
                                "action",
                                "title",
                                "body",
                                "send_id",
                                "mention",
                                "ask",
                                "request_work",
                            ])?;
                            names = named()?;
                            Destination::Board(BoardDestination::Open {
                                title: string("title")
                                    .ok_or_else(|| operation::invalid(name))?
                                    .to_owned(),
                            })
                        }
                        "discussion_reply" => {
                            only(&[
                                "action",
                                "discussion_id",
                                "reply_to",
                                "body",
                                "send_id",
                                "mention",
                                "ask",
                                "request_work",
                            ])?;
                            names = named()?;
                            Destination::Board(BoardDestination::Discussion {
                                discussion_id: value_id("discussion_id")?,
                            })
                        }
                        "message_member" => {
                            only(&[
                                "action",
                                "to",
                                "reply_to",
                                "body",
                                "send_id",
                                "needs_answer",
                            ])?;
                            let to = string("to").ok_or_else(|| operation::invalid(name))?;
                            match p.get("needs_answer").map(Value::as_bool) {
                                None | Some(Some(false)) => names.mention.push(to),
                                Some(Some(true)) => names.ask.push(to),
                                Some(None) => return Err(operation::invalid(name)),
                            }
                            Destination::Board(BoardDestination::Direct)
                        }
                        _ => {
                            only(&["action", "reply_to", "body", "send_id"])?;
                            value_id("reply_to")?;
                            Destination::Answer
                        }
                    };
                    Request::Send {
                        send_id,
                        destination,
                        body,
                        reply_to: optional_id("reply_to")?,
                        named: names,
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
                        .map_err(|e| match self.usage {
                            // The shared refusal is of an act, and ends by
                            // having the agent say that it waits.
                            BoardUse::ReadForPerson if e.code() == ErrorCode::Conflict => {
                                invalid(name, text::own_board_is_not_read_for_person())
                            }
                            _ => error(e),
                        })?;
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
            ErrorCode::Conflict if e.message() != workflow::QUESTION_ANSWERED => {
                invalid(WORKFLOW_CONTROL, text::BOARD_HAS_CLOSED)
            }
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
                named,
            } => {
                let mut addressed = targets(state, access.directory(), access.member_id(), &named)?;
                let (destination, answers) = match destination {
                    Destination::Board(destination) => (destination, None),
                    Destination::Answer => {
                        let board = access.snapshot(state).await.map_err(error)?;
                        let question = board
                            .posts
                            .iter()
                            .find(|post| Some(post.id) == reply_to)
                            .ok_or_else(missing)?;
                        (answer_to(question, &mut addressed), reply_to)
                    }
                };
                let request = BoardPostRequest {
                    request_id: request_id(session, send_id),
                    destination,
                    body: body.to_owned(),
                    reply_to,
                    addressed,
                    answers,
                };
                let receipt = access
                    .send(state, request, Vec::new())
                    .await
                    .map_err(error)?;
                let post = &receipt.post;
                let directory = access.directory_now(state).await;
                let mut sent = json!({
                    "run_id": run_id, "post_id": post.id, "seq": post.seq,
                    "already_sent": receipt.already_sent,
                    "recipients": reading::recipients(&directory, &receipt.deliveries),
                    "addressed_turns": receipt.addressed_turns,
                });
                if let Some(discussion_id) = reading::discussion(post) {
                    sent["discussion_id"] = json!(discussion_id);
                    sent["following"] = json!(receipt.following);
                }
                Ok(sent)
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
            Request::Messages { after } => {
                let board = access.snapshot(state).await.map_err(error)?;
                Ok(reading::messages(&board, access.member_id(), after))
            }
            Request::Post { id, discussion } => {
                let board = access.snapshot(state).await.map_err(error)?;
                let mut read = reading::post(&board, access.member_id(), id, discussion)
                    .ok_or_else(missing)?;
                if let Some(findings) = access.findings(state, id).await.map_err(error)? {
                    read["post"]["findings"] = json!(findings);
                }
                Ok(read)
            }
        }
    }
}

/// The members a send names, in the order given, so that a repeat of the
/// call makes the same request. An address nobody has is refused here with
/// what each member that would do is there for. Whether a member can still be reached is the store's
/// to check, together with the send.
fn targets(
    state: &AppState,
    directory: &BoardDirectory,
    sender: Uuid,
    named: &Named<'_>,
) -> Result<Vec<BoardTarget>, ToolError> {
    let specialist = |address: &str| {
        let address = member_address(address);
        directory
            .members
            .iter()
            .find(|m| is_specialist(m) && m.address.eq_ignore_ascii_case(address))
            .map(|m| m.id)
    };
    let known = |fits: &dyn Fn(&BoardMember) -> bool| {
        directory
            .members
            .iter()
            .filter(|m| m.available && fits(m) && m.id != sender)
            .map(|m| format!("{} ({})", m.address, m.responsibility))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let refused = |mut refusal: String| {
        mask_record_text(
            &mut refusal,
            &state.storage.registered_secret_values().current(),
        );
        invalid(WORKFLOW_CONTROL, refusal)
    };
    let member = |address: &str| {
        addressee(directory, address).ok_or_else(|| {
            let given = member_address(address);
            refused(if specialist(address).is_some() {
                text::specialist_takes_only_work(given)
            } else {
                format!(
                    "Nothing was posted. `{given}` is not the address of a member of this board \
                     who can be sent a post. Those who can be: {}.",
                    known(&takes_mail)
                )
            })
        })
    };
    let mentions = named
        .mention
        .iter()
        .map(|a| member(a).map(|member_id| BoardTarget::Mention { member_id }));
    let questions = named
        .ask
        .iter()
        .map(|a| member(a).map(|member_id| BoardTarget::Question { member_id }));
    let work = named.work.iter().map(|(address, task)| {
        let member_id = specialist(address).ok_or_else(|| {
            refused(text::not_a_specialist(
                member_address(address),
                &known(&is_specialist),
            ))
        })?;
        Ok::<_, ToolError>(BoardTarget::Specialist {
            member_id,
            task: (*task).to_owned(),
        })
    });
    mentions.chain(questions).chain(work).collect()
}

/// An answer goes where the question was asked. The store adds the asker to
/// a public answer's recipients itself.
fn answer_to(question: &BoardPost, addressed: &mut Vec<BoardTarget>) -> BoardDestination {
    match reading::discussion(question) {
        Some(discussion_id) => BoardDestination::Discussion { discussion_id },
        None => {
            addressed.push(BoardTarget::Mention {
                member_id: question.author_id,
            });
            BoardDestination::Direct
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
    // Check before even a retry can ask the person to approve a
    // post the store cannot accept. Match the directory's address rules.
    if let Request::Send { named, .. } = &call.request {
        let mut unique = std::collections::HashSet::new();
        for (address, _) in &named.work {
            if !unique.insert(member_address(address).to_ascii_lowercase()) {
                return Err(invalid(
                    WORKFLOW_CONTROL,
                    swage_storage::model::DUPLICATE_SPECIALIST,
                ));
            }
        }
    }
    let board = access
        .snapshot(state)
        .await
        .map_err(|e| configuration_call_error(WORKFLOW_CONTROL, e))?;
    // The store alone compares contents, including text masked in a snapshot.
    if let Request::Send { send_id, .. } = &call.request
        && already_sent(&board, access.member_id(), session, send_id)
    {
        return Ok(());
    }
    if board.ended {
        return Err(invalid(WORKFLOW_CONTROL, text::BOARD_HAS_CLOSED));
    }
    let discussion_of = |id: Uuid| {
        board
            .posts
            .iter()
            .find(|p| p.id == id)
            .map(reading::discussion)
    };
    let on_discussion = |id: Uuid, discussion: Uuid| discussion_of(id) == Some(Some(discussion));
    let found = match call.request {
        Request::Follow { discussion, .. } => on_discussion(discussion, discussion),
        Request::Send {
            destination,
            reply_to,
            named,
            ..
        } => {
            for target in targets(state, access.directory(), access.member_id(), &named)? {
                let (BoardTarget::Mention { member_id }
                | BoardTarget::Question { member_id }
                | BoardTarget::Specialist { member_id, .. }) = target;
                if let Some(gone) = board
                    .directory
                    .members
                    .iter()
                    .find(|m| m.id == member_id && !m.available)
                {
                    return Err(invalid(
                        WORKFLOW_CONTROL,
                        workflow::no_longer_available(&gone.address),
                    ));
                }
            }
            match destination {
                Destination::Board(BoardDestination::Discussion { discussion_id }) => {
                    on_discussion(discussion_id, discussion_id)
                        && reply_to.is_none_or(|id| on_discussion(id, discussion_id))
                }
                Destination::Board(_) => reply_to.is_none_or(|id| discussion_of(id).is_some()),
                Destination::Answer => {
                    if board.deliveries.iter().any(|d| {
                        Some(d.post_id) == reply_to
                            && d.member_id == access.member_id()
                            && d.answer_post_id.is_some()
                    }) {
                        return Err(invalid(WORKFLOW_CONTROL, workflow::QUESTION_ANSWERED));
                    }
                    reply_to.is_some_and(|id| discussion_of(id).is_some())
                }
            }
        }
        Request::Read { .. } | Request::Messages { .. } | Request::Post { .. } => true,
    };
    if !found {
        return Err(missing(usage, ctx));
    }
    Ok(())
}

pub(super) async fn approval_note(
    state: &AppState,
    ctx: &dyn ToolContext,
    p: &Value,
) -> Option<String> {
    let run = state
        .storage
        .get_workflow_run(id(&p["run_id"], WORKFLOW_CONTROL, "run_id").ok()?)
        .await
        .ok()??;
    let name = workflow::RunName::of(state, &run);
    let act = match p["action"].as_str()? {
        "discussion_open" => "Open a public discussion in your name",
        "discussion_reply" => "Post a public reply in your name",
        "message_member" => "Send a private message in your name",
        "answer_member" => "Answer a question in your name",
        "discussion_follow" => "Start sending you updates from this discussion",
        "discussion_leave" => "Stop sending you updates from this discussion",
        _ => return None,
    };
    if sent_before(state, ctx, p).await {
        return Some(format!(
            "This was already sent to the board of “{name}” ({}). Approving it again posts nothing \
             more and starts no new work.",
            run.id
        ));
    }
    // A yes to this starts work, so the person is told whose.
    let starts: Vec<_> = p["request_work"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|request| request["to"].as_str())
        .map(|to| format!("@{}", member_address(to)))
        .collect();
    let starts = if starts.is_empty() {
        String::new()
    } else {
        format!(" This starts new work by {}.", starts.join(", "))
    };
    Some(format!(
        "{act} on the board of “{name}” ({}).{starts}",
        run.id
    ))
}

/// Whether a call for the person repeats a send the board already has. One
/// that cannot be read is described as the send it would be.
async fn sent_before(state: &AppState, ctx: &dyn ToolContext, p: &Value) -> bool {
    let Ok(call) = Call::parse(BoardUse::TakePartForPerson, p) else {
        return false;
    };
    let Request::Send { send_id, .. } = &call.request else {
        return false;
    };
    let Ok((access, session)) = call.access(state, ctx).await else {
        return false;
    };
    access
        .snapshot(state)
        .await
        .is_ok_and(|board| already_sent(&board, access.member_id(), session, send_id))
}
