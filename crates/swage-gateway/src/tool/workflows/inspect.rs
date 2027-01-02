use super::super::workflow_run_status::{self as status, never_goes_on};
use super::{
    AppState, Operation, ToolContext, ToolError, Value, WORKFLOW_INSPECT, failed, id, invalid,
    json, questions, route, topic,
};
use swage_protocol::client::workflow::WorkflowRunStatusRequest;
use swage_storage::WorkflowRunRecord;
use uuid::Uuid;

use crate::workflow::RunReader;

const NAME: &str = WORKFLOW_INSPECT;

fn request(p: &Value) -> Result<WorkflowRunStatusRequest, ToolError> {
    let mut request = p.clone();
    let obj = request
        .as_object_mut()
        .ok_or_else(|| invalid(NAME, "Missing arguments."))?;
    for key in [
        "view",
        "any_topic",
        "topic_id",
        "task",
        "question_id",
        "page",
    ] {
        obj.remove(key);
    }
    serde_json::from_value(request).map_err(|e| invalid(NAME, e))
}

pub(super) fn validate(p: &Value) -> Result<(), ToolError> {
    if let Some(value) = p.get("run_id") {
        id(value, NAME, "run_id")?;
    }
    if let Some(value) = p.get("topic_id").filter(|v| **v != "current") {
        id(value, NAME, "topic_id")?;
    }
    let selectors = [
        "question_id",
        "worker_id",
        "event_seq",
        "before_worker_seq",
        "before_event_seq",
    ];
    let count = selectors
        .iter()
        .filter(|key| p.get(**key).is_some())
        .count();
    if count > 1 || (count > 0 && (p.get("run_id").is_none() || p.get("view").is_some())) {
        return Err(invalid(
            NAME,
            "Read one question, worker or event page at a time with its run_id.",
        ));
    }
    request(p)?;
    Ok(())
}

fn session(ctx: &dyn ToolContext) -> Result<Uuid, ToolError> {
    ctx.session_id().parse().map_err(|e| invalid(NAME, e))
}

/// The run's page in the app, where the person can open what an agent is not
/// shown.
fn page(run_id: Uuid) -> String {
    format!("/workflow-runs/{run_id}")
}

async fn ending(
    state: &AppState,
    run: WorkflowRunRecord,
    anywhere: bool,
    session_id: Uuid,
) -> Result<Value, ToolError> {
    let output = run.final_output.clone();
    let mut value =
        super::super::workflow_run_account::account(state, run, RunReader::Session(session_id))
            .await
            .map_err(|e| failed(NAME, e))?;
    let fields = value.as_object_mut().expect("run account");
    if let Some(Value::Object(mut account)) = fields.remove("account") {
        fields.append(&mut account);
        // The topic-only account never included the run's return value.
        if anywhere {
            value["final_output"] = json!(output);
        }
    }
    Ok(value)
}

async fn read(
    state: &AppState,
    ctx: &dyn ToolContext,
    run: &WorkflowRunRecord,
    here: bool,
    request: &WorkflowRunStatusRequest,
    only: Option<&Value>,
) -> Result<Value, ToolError> {
    let mut value = status::run_value(state, run, request, session(ctx)?)
        .await
        .map_err(|e| failed(NAME, e))?;
    value["view_url"] = json!(page(run.id));
    let questions = questions::for_run(state, ctx, run, here, only, false).await?;
    let fields = value.as_object_mut().expect("run");
    for key in ["holds", "open_hold_count", "latest_decision_seq"] {
        fields.remove(key);
    }
    if request.run_id.is_none() {
        fields.retain(|key, _| {
            matches!(
                key.as_str(),
                "view_url"
                    | "run_id"
                    | "script_name"
                    | "task"
                    | "created_at"
                    | "state"
                    | "active_worker_count"
            )
        });
    } else if request.event_seq.is_none()
        && let Some(events) = fields
            .get_mut("pending_events")
            .and_then(Value::as_array_mut)
    {
        for event in events {
            // Only summarise an event by reference when the question is
            // still available. A script can leave the event pending after
            // taking its answer, or post a decision in its own format.
            let seq = event["seq"].as_u64().expect("pending event sequence");
            let reference = questions::event_reference(run.id, seq);
            if questions.iter().any(|q| q["question_id"] == reference) {
                event["question_id"] = Value::String(reference);
                let event = event.as_object_mut().expect("pending event");
                event.remove("payload");
                event.remove("payload_omitted");
            }
        }
    }
    value["questions"] = Value::Array(questions);
    Ok(value)
}

/// All current inspection calls, including board reads, page the answer
/// left by their own grant. The previous spelling still serves saved
/// programmes with their original contract.
pub(super) async fn paged(
    op: &Operation,
    mut p: Value,
    ctx: &dyn ToolContext,
) -> Result<Value, ToolError> {
    let state =
        super::super::require_gateway_state(ctx, NAME, "This tool needs a gateway session.")?;
    if p["page"].get("cursor").is_some() && p.get("acknowledge_run_ids").is_some() {
        return Err(swage_tool::operation::invalid(NAME));
    }
    let mut args = p.clone();
    // A continuation is a read, never another acknowledgement.
    if let Some(fields) = args.as_object_mut() {
        fields.remove("acknowledge_run_ids");
    }
    let read = super::super::record_read::Read::new(NAME, args, "page", ctx).await?;
    if let Some(fields) = p.as_object_mut() {
        fields.remove("page");
    }
    let mut value = if let Some(usage) = super::board::usage(op.grant.name) {
        super::board::Call::parse(usage, &p)?
            .execute(state, ctx)
            .await?
    } else {
        execute(op, p, ctx).await?
    };
    let rows = [
        "posts",
        "discussions",
        "journal",
        "workers",
        "questions",
        "runs",
        "ended_runs",
    ]
    .into_iter()
    .filter(|key| value[*key].is_array())
    .max_by_key(|key| value[*key].to_string().len());
    swage_core::secret_masking::mask_json_strings(
        &mut value,
        &state.storage.registered_secret_values().current(),
    );
    let mut page = read.page(value, rows)?;
    if page["truncated"] == true {
        page.as_object_mut()
            .expect("board page")
            .remove("next_after_post_seq");
    }
    Ok(page)
}

async fn execute(op: &Operation, p: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
    let state =
        super::super::require_gateway_state(ctx, NAME, "This tool needs a gateway session.")?;
    let own = topic(state, ctx, NAME).await?;
    if p["view"] == "questions" {
        return questions::holds(state, own).await;
    }
    let anywhere = op.grant.name == "workflow";
    let request = request(&p)?;
    let error = |e| failed(NAME, e);
    let mut ended = Vec::new();
    let mut runs = Vec::new();
    if let Some(run_id) = request.run_id {
        let run = state
            .storage
            .get_workflow_run(run_id)
            .await
            .map_err(error)?
            .filter(|r| anywhere || r.topic_id == own)
            .ok_or_else(|| failed(NAME, format!("workflow run {run_id} was not found")))?;
        if p["view"] == "journal" {
            let mut journal = route("get_workflow_run", run_id, ctx).await?;
            journal["view_url"] = json!(page(run_id));
            return Ok(journal);
        }
        if p["view"] == "ending" {
            let mut ending = ending(state, run, anywhere, session(ctx)?).await?;
            ending["view_url"] = json!(page(run_id));
            return Ok(ending);
        }
        runs.push(
            read(
                state,
                ctx,
                &run,
                run.topic_id == own,
                &request,
                p.get("question_id"),
            )
            .await?,
        );
    } else {
        let target = if anywhere && p["topic_id"] != "current" {
            id(&p["topic_id"], NAME, "topic_id")?
        } else {
            own
        };
        for run in state
            .storage
            .list_workflow_runs(target)
            .await
            .map_err(error)?
        {
            if p["task"]
                .as_str()
                .is_some_and(|task| run.task.as_deref() != Some(task))
            {
                continue;
            }
            if never_goes_on(&run) {
                if anywhere {
                    ended.push(run);
                }
            } else {
                runs.push(read(state, ctx, &run, run.topic_id == own, &request, None).await?);
            }
        }
    }
    let (ended_runs, more) = if anywhere {
        // A topic listing has no acknowledgement cursor. Include every
        // matching ending, even those this session has already seen.
        ended.sort_by_cached_key(|run| {
            let settled = run.completed_at.or_else(|| {
                let account = run.terminal_account.as_ref()?;
                account["settled_at"].as_str()?.parse().ok()
            });
            std::cmp::Reverse(settled.unwrap_or(run.created_at))
        });
        let notices = ended
            .into_iter()
            .map(crate::workflow::ending_notice)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| failed(NAME, e.message()))?;
        (notices, false)
    } else {
        let session = session(ctx)?;
        if let Some(ids) = request.acknowledge_run_ids {
            state
                .storage
                .acknowledge_workflow_runs(own, &format!("lead:{session}"), &ids)
                .await
                .map_err(error)?;
        }
        status::endings(state, own, session)
            .await
            .map_err(|e| failed(NAME, e))?
    };
    Ok(json!({"runs":runs,"ended_runs":ended_runs,"more_ended_runs":more}))
}
