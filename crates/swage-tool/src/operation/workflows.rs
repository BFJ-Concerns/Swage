//! The names of former tools remain grants. Access across topics, including
//! use of a board for the person, always needs an explicit grant.
//! In particular, granting inspection must never give workflow_hold, which
//! includes answering as well as listing holds.

use super::{Grant, JoinedTool, Operation};
use crate::session_policy::{
    CallConcurrency,
    CallEffect::{self, Act, Observe, StandIn},
};
use serde_json::{Value, json};

const fn grant(name: &'static str, aliases: &'static [&'static str]) -> Grant {
    Grant {
        name,
        aliases,
        named_only: false,
    }
}

static START: Grant = grant("workflow_run", &[]);
static LIST: Grant = grant("workflow_list", &["workflow_scripts"]);
static SAVE: Grant = grant("workflow_save", &["workflow_scripts"]);
static STATUS: Grant = grant("workflow_run_status", &["workflow_inspect"]);
static ACCOUNT: Grant = grant("workflow_run_account", &["workflow_inspect"]);
static HOLD: Grant = grant("workflow_hold", &["workflow_control"]);
static EVENT: Grant = grant("run_event_post", &["workflow_control"]);
static BOARD_READ: Grant = grant("workflow_board_read", &["workflow_inspect"]);
static BOARD_POST: Grant = grant("workflow_board_post", &["workflow_control"]);
static READ_FOR_PERSON: Grant = explicit("workflow_board_read_for_person");
static POST_FOR_PERSON: Grant = explicit("workflow_board_post_for_person");
static ANY: Grant = explicit("workflow");
static PERSON: Grant = explicit("workflow_question");

const fn explicit(name: &'static str) -> Grant {
    Grant {
        name,
        aliases: &[],
        named_only: true,
    }
}

const fn op(id: &'static str, grant: &'static Grant, effect: CallEffect) -> Operation {
    Operation {
        id,
        grant,
        effect,
        concurrency: None,
        action: None,
    }
}

const fn route(id: &'static str, grant: &'static Grant, effect: CallEffect) -> Operation {
    Operation {
        id,
        grant,
        effect,
        concurrency: None,
        action: Some(id),
    }
}

static RUN: Operation = Operation {
    id: "run",
    grant: &START,
    effect: Act,
    concurrency: Some(CallConcurrency::Concurrent),
    action: None,
};
static LIST_HERE: Operation = op("list", &LIST, Observe);
static WRITE: Operation = op("save", &SAVE, Act);
static LIST_SCRIPTS: Operation = route("list_workflow_scripts", &ANY, Observe);
static READ: Operation = route("get_workflow_script", &ANY, Observe);
static RUNS: Operation = op("status", &STATUS, Observe);
static ACKNOWLEDGE: Operation = op("acknowledge", &STATUS, Act);
static ENDING: Operation = op("ending", &ACCOUNT, Observe);
static QUESTIONS: Operation = op("questions", &HOLD, Observe);
static LIST_RUNS: Operation = route("list_workflow_runs", &ANY, Observe);
static DETAIL: Operation = route("get_workflow_run", &ANY, Observe);
static DISCUSSIONS: Operation = op("discussions", &BOARD_READ, Observe);
static THEIR_DISCUSSIONS: Operation = op("discussions", &READ_FOR_PERSON, Observe);
static PARTICIPATE: Operation = op("discuss", &BOARD_POST, Act);
static PARTICIPATE_FOR_PERSON: Operation = op("discuss", &POST_FOR_PERSON, StandIn);
static ANSWER: Operation = op("answer", &HOLD, Act);
static POST: Operation = op("post", &EVENT, Act);
static STOP: Operation = route("cancel_workflow_run", &ANY, Act);
static RESUME: Operation = route("resume_workflow_run", &ANY, Act);
static GIVE_VERDICT: Operation = route("answer_workflow_run_hold", &PERSON, StandIn);
static SEND_EVENT: Operation = route("post_workflow_run_event", &PERSON, StandIn);

// Route help has the same approval subject as the route, but explaining
// a change neither makes it nor acts on the person's behalf.
static EXPLAIN_STOP: Operation = route(STOP.id, &ANY, Observe);
static EXPLAIN_RESUME: Operation = route(RESUME.id, &ANY, Observe);
static EXPLAIN_VERDICT: Operation = route(GIVE_VERDICT.id, &PERSON, Observe);
static EXPLAIN_EVENT: Operation = route(SEND_EVENT.id, &PERSON, Observe);

/// A former call keeps its arguments and result shape, including a route's
/// path, query and body. Select its precise grant even for a direct call
/// that supplies this form itself.
fn previous(name: &str, args: &Value) -> Option<&'static Operation> {
    match name {
        "workflow_list" => Some(&LIST_HERE),
        "workflow_save" => Some(&WRITE),
        "workflow_run_status" => Some(status(args)),
        "workflow_run_account" => Some(&ENDING),
        "workflow_hold" => match args["action"].as_str()? {
            "list" => Some(&QUESTIONS),
            "answer" => Some(&ANSWER),
            _ => None,
        },
        "run_event_post" => Some(&POST),
        "workflow" | "workflow_question" => {
            let action = args["operation"].as_str()?;
            TOOLS
                .iter()
                .flat_map(|tool| tool.operations.iter().copied())
                .find(|op| {
                    op.grant.name == name
                        && op.action == Some(action)
                        && (args["explain"] != true || op.effect == Observe)
                })
        }
        _ => None,
    }
}

fn adapt(ops: &[&Operation], name: &str, args: &Value) -> Option<Value> {
    ops.contains(&previous(name, args)?)
        .then(|| json!({"previous":name, "call":args}))
}

fn select(
    args: &Value,
    current: fn(&Value) -> Option<&'static Operation>,
) -> Option<&'static Operation> {
    if let Some(name) = args.get("previous") {
        return previous(name.as_str()?, args.get("call")?);
    }
    current(args)
}

fn scripts(args: &Value) -> Option<&'static Operation> {
    match args["action"].as_str()? {
        "list" if args.get("topic_id").is_some() => Some(&LIST_SCRIPTS),
        "list" => Some(&LIST_HERE),
        "read" => Some(&READ),
        "save" | "update" if args.get("topic_id").is_none() => Some(&WRITE),
        _ => None,
    }
}

fn status(args: &Value) -> &'static Operation {
    if args["acknowledge_run_ids"].is_null() {
        &RUNS
    } else {
        &ACKNOWLEDGE
    }
}

fn inspect(args: &Value) -> Option<&'static Operation> {
    let listing = args.get("topic_id").is_some();
    let anywhere = args["any_topic"] == true;
    let one = args.get("run_id").is_some();
    let view = args.get("view").map_or(Some(""), Value::as_str)?;
    if matches!(view, "discussions" | "messages") {
        return Some(if args["for_person"] == true {
            &THEIR_DISCUSSIONS
        } else {
            &DISCUSSIONS
        });
    }
    if ["for_person", "discussion_id", "post_id", "after_post_seq"]
        .iter()
        .any(|key| args.get(*key).is_some())
        || (listing && one)
        || (anywhere && !one)
        || (!listing && args.get("task").is_some())
        || ((listing || anywhere || !view.is_empty()) && args.get("acknowledge_run_ids").is_some())
    {
        return None;
    }
    match view {
        "" if listing => Some(&LIST_RUNS),
        "" | "ending" | "journal" if anywhere => Some(&DETAIL),
        "questions" if !one && !listing => Some(&QUESTIONS),
        "ending" if one => Some(&ENDING),
        "" => Some(status(args)),
        _ => None,
    }
}

fn control(args: &Value) -> Option<&'static Operation> {
    let stands_in = args["for_person"] == true;
    match args["action"].as_str()? {
        "discussion_open" | "discussion_reply" | "discussion_follow" | "discussion_leave"
        | "message_member" | "answer_member" => Some(if stands_in {
            &PARTICIPATE_FOR_PERSON
        } else {
            &PARTICIPATE
        }),
        _ if [
            "discussion_id",
            "title",
            "send_id",
            "body",
            "reply_to",
            "mention",
            "ask",
            "to",
            "needs_answer",
        ]
        .iter()
        .any(|key| args.get(*key).is_some()) =>
        {
            None
        }
        "stop" if !stands_in => Some(&STOP),
        "resume" if !stands_in => Some(&RESUME),
        "post_event" => Some(if stands_in { &SEND_EVENT } else { &POST }),
        "answer" => match args["question_id"].as_str()?.split_once(':')?.0 {
            "hold" => Some(if stands_in { &GIVE_VERDICT } else { &ANSWER }),
            "event" => Some(if stands_in { &SEND_EVENT } else { &POST }),
            _ => None,
        },
        _ => None,
    }
}

const SCRIPTS: &[&Operation] = &[&LIST_HERE, &WRITE, &LIST_SCRIPTS, &READ];
const INSPECT: &[&Operation] = &[
    &RUNS,
    &ACKNOWLEDGE,
    &ENDING,
    &QUESTIONS,
    &LIST_RUNS,
    &DETAIL,
    &DISCUSSIONS,
    &THEIR_DISCUSSIONS,
];
const CONTROL: &[&Operation] = &[
    &ANSWER,
    &POST,
    &STOP,
    &RESUME,
    &GIVE_VERDICT,
    &SEND_EVENT,
    &EXPLAIN_STOP,
    &EXPLAIN_RESUME,
    &EXPLAIN_VERDICT,
    &EXPLAIN_EVENT,
    &PARTICIPATE,
    &PARTICIPATE_FOR_PERSON,
];

pub(super) const TOOLS: &[JoinedTool] = &[
    JoinedTool {
        name: "workflow_run",
        operations: &[&RUN],
        select: |_| Some(&RUN),
        adapt: |_, _| None,
    },
    JoinedTool {
        name: "workflow_scripts",
        operations: SCRIPTS,
        select: |args| select(args, scripts),
        adapt: |name, args| adapt(SCRIPTS, name, args),
    },
    JoinedTool {
        name: "workflow_inspect",
        operations: INSPECT,
        select: |args| select(args, inspect),
        adapt: |name, args| adapt(INSPECT, name, args),
    },
    JoinedTool {
        name: "workflow_control",
        operations: CONTROL,
        select: |args| select(args, control),
        adapt: |name, args| adapt(CONTROL, name, args),
    },
];
