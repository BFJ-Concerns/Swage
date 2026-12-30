//! A decision can be a hold or an event. Its reference binds it to the
//! run and the original question, without asking the agent to construct
//! the script's event or echo its nonce.

use super::{
    AppState, Grant, ToolContext, ToolError, Uuid, Value, WORKFLOW_CONTROL, WORKFLOW_INSPECT,
    WORKFLOW_RUN, failed, has, id, invalid, json, may_read,
};
use crate::config_change::AgentCaller;
use swage_storage::{OpenWorkflowQuestion, WorkflowRunRecord};

pub(super) fn event_reference(run: Uuid, seq: u64) -> String {
    format!("event:{run}:{seq}")
}

pub(super) fn reference(run: Uuid, q: &OpenWorkflowQuestion) -> String {
    match q.hold_id {
        Some(hold) => format!("hold:{run}:{hold}"),
        None => event_reference(run, q.event_seq.expect("event question")),
    }
}

pub(super) fn target(p: &Value) -> Result<Uuid, ToolError> {
    let bad = || invalid(WORKFLOW_CONTROL, "Invalid question_id.");
    let run = p["question_id"]
        .as_str()
        .and_then(|s| s.split(':').nth(1))
        .and_then(|s| s.parse::<Uuid>().ok())
        .ok_or_else(bad)?;
    if let Some(given) = p.get("run_id")
        && id(given, WORKFLOW_CONTROL, "run_id")? != run
    {
        return Err(invalid(
            WORKFLOW_CONTROL,
            "The question belongs to a different run.",
        ));
    }
    Ok(run)
}

pub(super) async fn open(
    state: &AppState,
    run: Uuid,
    p: &Value,
) -> Result<OpenWorkflowQuestion, ToolError> {
    state
        .storage
        .open_workflow_questions(run)
        .await
        .map_err(|e| failed(WORKFLOW_CONTROL, e))?
        .into_iter()
        .find(|q| p["question_id"] == reference(run, q))
        .ok_or_else(|| {
            failed(
                WORKFLOW_CONTROL,
                "This question is no longer open or was not found.",
            )
        })
}

fn project(run: Uuid, q: &OpenWorkflowQuestion, may: &str, whole: bool) -> Value {
    let mut question = json!({"question_id":reference(run,q),"may_answer":may});
    if !whole
        && q.content.to_string().len() + serde_json::to_string(&q.verdicts).expect("verdicts").len()
            > 1024
    {
        question["details_omitted"] = json!(true);
        return question;
    }
    question["asks"] = q.content.clone();
    question["verdicts"] = json!(q.verdicts);
    // The run's page recognises this same form in triageQuestion.
    if q.nonce.is_some()
        && q.content["findings"].is_array()
        && ["land", "fix", "park"]
            .iter()
            .all(|v| q.verdicts.iter().any(|s| s == v))
    {
        question["answer_fields"] = json!({"dispositions":swage_protocol::client::workflow::WorkflowFindingDisposition::list_schema()});
    }
    question
}

pub(super) async fn for_run(
    state: &AppState,
    ctx: &dyn ToolContext,
    run: &WorkflowRunRecord,
    here: bool,
    only: Option<&Value>,
    holds_only: bool,
) -> Result<Vec<Value>, ToolError> {
    let questions = state
        .storage
        .open_workflow_questions(run.id)
        .await
        .map_err(|e| failed(WORKFLOW_INSPECT, e))?;
    let stand_in = if !questions.is_empty() && has(ctx, Grant::Question) {
        let caller = AgentCaller::from_tool("workflow_question", ctx)?.into();
        crate::stand_in::refuse_own_run(state, &caller, run)
            .await
            .is_ok()
    } else {
        false
    };
    let hold = here && has(ctx, Grant::Hold);
    let event = here && has(ctx, Grant::Event);
    let mut out = Vec::new();
    for q in questions {
        if holds_only && q.hold_id.is_none() {
            continue;
        }
        if only.is_some_and(|wanted| *wanted != reference(run.id, &q)) {
            continue;
        }
        let own = if q.hold_id.is_some() { hold } else { event };
        let may = if own {
            "yourself"
        } else if stand_in {
            "for_person"
        } else {
            "no"
        };
        out.push(project(run.id, &q, may, only.is_some() || holds_only));
    }
    if only.is_some() && out.is_empty() {
        return Err(failed(
            WORKFLOW_INSPECT,
            "No such open question on this run.",
        ));
    }
    Ok(out)
}

pub(super) async fn holds(state: &AppState, topic: Uuid) -> Result<Value, ToolError> {
    let holds = state
        .storage
        .list_open_workflow_run_holds(topic)
        .await
        .map_err(|e| failed(WORKFLOW_INSPECT, e))?;
    let questions = holds
        .into_iter()
        .map(|hold| {
            json!({
                "run_id":hold.run_id,"view_url":format!("/workflow-runs/{}",hold.run_id),
                "question_id":format!("hold:{}:{}",hold.run_id,hold.id),
                "asks":hold.content,"verdicts":hold.verdicts,"may_answer":"yourself"
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({"questions":questions}))
}

pub(in crate::tool) async fn parked(
    state: &AppState,
    ctx: &dyn ToolContext,
    result: &mut Value,
) -> Result<(), ToolError> {
    let reads = may_read(ctx, Grant::Status).await || may_read(ctx, Grant::Workflow).await;
    if result["state"] != "parked" || !(reads || may_read(ctx, Grant::Hold).await) {
        return Ok(());
    }
    let run = id(&result["id"], WORKFLOW_RUN, "run_id")?;
    let run = state
        .storage
        .get_workflow_run(run)
        .await
        .map_err(|e| failed(WORKFLOW_RUN, e))?
        .ok_or_else(|| failed(WORKFLOW_RUN, "The workflow run was not found."))?;
    result["questions"] = Value::Array(for_run(state, ctx, &run, true, None, !reads).await?);
    if !reads {
        // Mark the scope even when no question was omitted. The caller
        // may see holds but cannot tell whether the run asked by event.
        result["questions_may_be_incomplete"] = Value::Bool(true);
    }
    Ok(())
}
