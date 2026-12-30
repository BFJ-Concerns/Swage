use super::{
    AppState, CallEffect, Operation, ToolContext, ToolError, Uuid, Value, WORKFLOW_CONTROL, failed,
    id, invalid, json, questions, route, topic,
};
use crate::{
    config_change::{AgentCaller, RouteCaller},
    error::{Json, Path},
    workflow::{self, RunEventSource},
};
use axum::extract::State;
use swage_protocol::client::workflow::{AnswerWorkflowRunHoldRequest, PostWorkflowRunEventRequest};
use swage_storage::OpenWorkflowQuestion;

const NAME: &str = WORKFLOW_CONTROL;

pub(super) fn validate(p: &Value) -> Result<(), ToolError> {
    match p["action"].as_str() {
        Some("answer") => {
            questions::target(p)?;
            if !p["verdict"].is_string() {
                return Err(invalid(NAME, "Missing verdict."));
            }
            if let Some(fields) = p.get("fields") {
                if !fields.is_object() {
                    return Err(invalid(NAME, "Answer fields must be an object."));
                }
                if p["question_id"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("hold:"))
                    && fields != &json!({})
                {
                    return Err(invalid(
                        NAME,
                        "This question takes only a verdict and an optional note.",
                    ));
                }
                if ["nonce", "verdict", "note"]
                    .iter()
                    .any(|key| fields.get(*key).is_some())
                {
                    return Err(invalid(
                        NAME,
                        "The answer fields cannot replace the question, verdict or note.",
                    ));
                }
            }
        }
        Some("post_event") => {
            id(&p["run_id"], NAME, "run_id")?;
            if !p["kind"].is_string() || p.get("payload").is_none() {
                return Err(invalid(NAME, "Missing event kind or payload."));
            }
        }
        _ => {
            id(&p["run_id"], NAME, "run_id")?;
        }
    }
    Ok(())
}

fn decision(q: &OpenWorkflowQuestion, p: &Value) -> Result<PostWorkflowRunEventRequest, ToolError> {
    // An event can offer distinct choices that differ only in whitespace.
    // Send the exact option the script offered.
    let Some(verdict) = q.verdicts.iter().find(|v| p["verdict"] == v.as_str()) else {
        return Err(invalid(
            NAME,
            "The verdict was not offered. The question is still open.",
        ));
    };
    let mut payload = p.get("fields").cloned().unwrap_or_else(|| json!({}));
    payload["nonce"] = json!(q.nonce);
    payload["verdict"] = json!(verdict);
    if let Some(note) = p["note"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        payload["note"] = json!(note);
    }
    Ok(PostWorkflowRunEventRequest {
        kind: "decision.answer".into(),
        payload,
    })
}

fn post(p: &Value) -> PostWorkflowRunEventRequest {
    PostWorkflowRunEventRequest {
        kind: p["kind"].as_str().unwrap_or_default().trim().to_owned(),
        payload: p["payload"].clone(),
    }
}

fn hold(hold_id: Uuid, p: &Value) -> AnswerWorkflowRunHoldRequest {
    AnswerWorkflowRunHoldRequest {
        hold_id,
        verdict: p["verdict"].as_str().unwrap_or_default().to_owned(),
        note: p["note"].as_str().map(str::to_owned),
    }
}

/// Project to the same route the person's page uses for preflight and the
/// explanation beneath the question. Execution resolves the target again.
pub(crate) async fn stand_in_call(state: &AppState, p: &Value) -> Result<Option<Value>, ToolError> {
    if p["previous"] == "workflow_question" {
        return Ok((p["call"]["explain"] != true).then(|| p["call"].clone()));
    }
    if p["for_person"] != true {
        return Ok(None);
    }
    validate(p)?;
    let (run, action, body) = if p["action"] == "answer" {
        let run = questions::target(p)?;
        let q = questions::open(state, run, p).await?;
        match q.hold_id {
            Some(hold_id) => (run, "answer_workflow_run_hold", json!(hold(hold_id, p))),
            None => (run, "post_workflow_run_event", json!(decision(&q, p)?)),
        }
    } else {
        (
            id(&p["run_id"], NAME, "run_id")?,
            "post_workflow_run_event",
            json!(post(p)),
        )
    };
    Ok(Some(
        json!({"operation":action,"path":{"id":run},"body":body}),
    ))
}

pub(super) async fn execute(
    op: &Operation,
    p: Value,
    ctx: &dyn ToolContext,
) -> Result<Value, ToolError> {
    let state =
        super::super::require_gateway_state(ctx, NAME, "This tool needs a gateway session.")?;
    let answer = p["action"] == "answer";
    let run_id = if answer {
        questions::target(&p)?
    } else {
        id(&p["run_id"], NAME, "run_id")?
    };
    if op.grant.name == "workflow" {
        let result = route(op.id, run_id, ctx).await?;
        return Ok(json!({"run_id":run_id,"state":result["state"],"ended":ended(&result)}));
    }
    let stands_in = op.effect == CallEffect::StandIn;
    let caller: RouteCaller = AgentCaller::from_tool(op.grant.name, ctx)?.into();
    let scope = if stands_in {
        None
    } else {
        Some(topic(state, ctx, NAME).await?)
    };
    let get = async || {
        state
            .storage
            .get_workflow_run(run_id)
            .await
            .map_err(|e| failed(NAME, e))?
            .filter(|r| scope.is_none_or(|topic| r.topic_id == topic))
            .ok_or_else(|| failed(NAME, format!("workflow run {run_id} was not found")))
    };
    let run = get().await?;
    if super::super::workflow_run_status::never_goes_on(&run) {
        return Err(failed(
            NAME,
            "This run has ended and takes no more answers or events.",
        ));
    }
    let error = |e: crate::error::ApiError| super::super::configuration_call_error(NAME, e);
    if stands_in {
        crate::stand_in::refuse_own_run(state, &caller, &run)
            .await
            .map_err(error)?;
    }
    let (request, seq) = if answer {
        let q = questions::open(state, run_id, &p).await?;
        if let Some(hold_id) = q.hold_id {
            let request = hold(hold_id, &p);
            let reply = if stands_in {
                Box::pin(workflow::answer_hold(
                    State(state.clone()),
                    caller,
                    Path(run_id),
                    Json(request),
                ))
                .await
                .map_err(error)?
                .0
            } else {
                Box::pin(workflow::answer_run_hold(
                    state,
                    request,
                    scope,
                    RunEventSource::of(&caller),
                ))
                .await
                .map_err(error)?
            };
            return Ok(json!({"answered":true,"run_id":run_id,"state":reply.run_state}));
        }
        (decision(&q, &p)?, q.event_seq)
    } else {
        (post(&p), None)
    };
    let awaited = !answer
        && workflow::awaits_event(state, run_id, &request.kind)
            .await
            .map_err(|e| failed(NAME, e))?;
    let response = if stands_in {
        Box::pin(workflow::post_for_person(
            state.clone(),
            caller,
            run_id,
            request,
            seq,
        ))
        .await
        .map_err(error)?
        .0
    } else {
        Box::pin(workflow::post_external_run_event(
            state,
            run_id,
            request,
            RunEventSource::of(&caller),
            scope,
            seq,
        ))
        .await
        .map_err(error)?
    };
    if answer {
        Ok(json!({"answered":true,"run_id":run_id,"state":get().await?.state}))
    } else {
        Ok(json!({"run_id":run_id,"seq":response.event.seq,"awaited":awaited}))
    }
}

fn ended(result: &Value) -> bool {
    result["terminal_account"].is_object()
        || result["state"]
            .as_str()
            .is_some_and(super::super::workflow_run_status::is_terminal_run_state)
}
