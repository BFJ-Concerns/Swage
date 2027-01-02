//! What the topic's workflow runs are doing and waiting on, for the agent
//! steering them.
//!
//! A lead that wakes into a fresh session has no transcript to tell it which
//! pipelines are parked on a decision. This tool answers that from the record:
//! every open run in the caller's topic with a bounded view of its pending
//! events. A lead can inspect a particular event without reading every report.

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_protocol::client::workflow::WorkflowRunStatusRequest;
use swage_storage::{WorkflowRunEventRecord, WorkflowRunRecord};
use swage_tool::context::ToolContext;
use uuid::Uuid;

use crate::{state::AppState, tool::Tool, tool_executor::GatewayToolContext};

pub const WORKFLOW_RUN_STATUS_TOOL: &str = "workflow_run_status";

/// Run states after which a run posts nothing and answers to nothing.
pub fn is_terminal_run_state(state: &str) -> bool {
    matches!(state, "completed" | "failed" | "cancelled")
}

/// Whether nothing will run `run` again: it has ended, or it was interrupted
/// and its account says it cannot resume.
pub(crate) fn never_goes_on(run: &WorkflowRunRecord) -> bool {
    is_terminal_run_state(&run.state)
        || (matches!(run.state.as_str(), "parked" | "interrupted")
            && run
                .terminal_account
                .as_ref()
                .is_some_and(|account| account["ending"]["ending"] == "interrupted_without_resume"))
}

const PAGE_SIZE: usize = 5;
const DECISION_BYTES: usize = 1024;

fn is_question(event: &WorkflowRunEventRecord) -> bool {
    event.source_surface == "script" && event.kind == "decision.needed"
}

/// `answered` holds the sequences of the questions whose answer the script has
/// taken. The event stays there to read until the script retires it, so the
/// question itself says whether it still wants an answer.
fn event_value(event: &WorkflowRunEventRecord, full: bool, answered: &[u64]) -> Value {
    let mut value = event_fields(event, full);
    if is_question(event) {
        value["answered"] = json!(answered.contains(&event.seq));
    }
    value
}

fn event_fields(event: &WorkflowRunEventRecord, full: bool) -> Value {
    if !full {
        let mut summary = json!({
            "seq": event.seq,
            "kind": excerpt(&event.kind),
            "posted_at": event.posted_at.to_rfc3339(),
            "source": {"surface": excerpt(&event.source_surface)},
        });
        if is_question(event) && event.payload.to_string().len() <= DECISION_BYTES {
            summary["payload"] = event.payload.clone();
        } else {
            summary["payload_omitted"] = json!(true);
        }
        return summary;
    }
    json!({
        "seq": event.seq,
        "kind": event.kind,
        "payload": event.payload,
        "posted_at": event.posted_at.to_rfc3339(),
        "source": {
            "surface": event.source_surface,
            "agent_id": event.source_agent_id,
            "session_id": event.source_session_id,
        },
    })
}

fn excerpt(text: &str) -> String {
    if text.len() <= 256 {
        return text.to_owned();
    }
    format!("{}…", &text[..text.floor_char_boundary(256)])
}

/// Both lists arrive in ascending sequence order. Use the first sequence on
/// the page as an exclusive cursor so new calls and gaps do not shift it.
fn recent_page<T>(
    entries: &[T],
    before: Option<u64>,
    seq: impl Fn(&T) -> u64,
) -> (std::ops::Range<usize>, Option<u64>) {
    let end = before.map_or(entries.len(), |limit| {
        entries.partition_point(|entry| seq(entry) < limit)
    });
    let start = end.saturating_sub(PAGE_SIZE);
    let next = (start > 0).then(|| seq(&entries[start]));
    (start..end, next)
}

pub(super) async fn run_value(
    state: &AppState,
    run: &WorkflowRunRecord,
    request: &WorkflowRunStatusRequest,
    session_id: Uuid,
) -> Result<Value, String> {
    let worker_id = request.worker_id;
    let ended = never_goes_on(run);
    let mut pending = state
        .storage
        .list_pending_workflow_run_events(run.id)
        .await
        .map_err(|error| error.to_string())?;
    let answered = state
        .storage
        .answered_workflow_questions(run.id)
        .await
        .map_err(|error| error.to_string())?;
    // Nobody can answer an ended run, so it lists no question left open. One
    // named by its sequence can still be read.
    if ended && request.event_seq.is_none() {
        pending.retain(|event| !is_question(event) || answered.contains(&event.seq));
    }
    // The store returns pending events in sequence order. A sequence cursor
    // remains valid as deliveries remove events from earlier pages.
    let (events, next_before) = if let Some(seq) = request.event_seq {
        let event = pending
            .iter()
            .find(|event| event.seq == seq)
            .ok_or_else(|| {
                format!(
                    "pending event {seq} was not found in workflow run {}",
                    run.id
                )
            })?;
        (vec![event_value(event, true, &answered)], None)
    } else {
        let (page, next) = recent_page(&pending, request.before_event_seq, |event| event.seq);
        (
            pending[page]
                .iter()
                .rev()
                .map(|event| event_value(event, false, &answered))
                .collect(),
            next,
        )
    };
    // A question must remain discoverable even after a burst of worker
    // reports, until the script has its answer.
    let latest_decision = pending
        .iter()
        .rev()
        .find(|event| !ended && is_question(event) && !answered.contains(&event.seq));
    let mut entries = state
        .storage
        .list_workflow_journal(run.id)
        .await
        .map_err(|error| error.to_string())?;
    let waiting_for = entries
        .iter()
        .filter(|entry| !ended && entry.kind == "await_event" && entry.status == "started")
        .filter_map(|entry| entry.request.get("kinds").and_then(Value::as_array))
        .flatten()
        .filter_map(Value::as_str)
        // A board with specialists always listens for these. Nothing the
        // run does next waits on one, and nobody can post one.
        .filter(|kind| *kind != swage_storage::BOARD_SPECIALIST_REQUESTED_EVENT)
        .map(excerpt)
        .collect::<Vec<_>>();
    let holds = state
        .storage
        .list_workflow_run_holds(run.id)
        .await
        .map_err(|error| error.to_string())?
        .into_iter()
        .filter(|hold| !ended && hold.state == "open")
        .collect::<Vec<_>>();
    let open_hold_count = holds.len();
    let holds = holds
        .into_iter()
        .take(PAGE_SIZE)
        .map(|hold| {
            let summary =
                json!({"id": hold.id, "content": hold.content, "verdicts": hold.verdicts});
            if summary.to_string().len() <= DECISION_BYTES {
                summary
            } else {
                json!({"id": hold.id, "details_omitted": true})
            }
        })
        .collect::<Vec<_>>();
    // Count admitted workers across the run, but project only this page.
    // An older, still active worker can outlive many newer, settled calls.
    entries.retain(crate::workflow::has_workflow_worker);
    let worker_count = entries.len();
    let mut oldest_active_worker_id = None;
    let mut active_worker_count = 0usize;
    // The call an interruption caught stays recorded as started until a
    // resumed run asks for it again. Nobody is at work on it meanwhile.
    let at_work = matches!(run.state.as_str(), "running" | "parked");
    for entry in &entries {
        if at_work && entry.status == "started" {
            oldest_active_worker_id.get_or_insert(entry.id);
            active_worker_count += 1;
        }
    }
    let (entries, next_before_worker_seq) = if let Some(id) = worker_id {
        entries.retain(|entry| entry.id == id);
        (entries, None)
    } else {
        let (page, next) = recent_page(&entries, request.before_worker_seq, |entry| entry.seq);
        (
            entries
                .into_iter()
                .skip(page.start)
                .take(page.len())
                .collect(),
            next,
        )
    };
    let workers = crate::workflow::journal_with_live_workers(
        state,
        run.id,
        entries,
        worker_id.is_some(),
        crate::workflow::RunReader::Session(session_id),
    )
    .await?
    .into_iter()
    .filter(|entry| entry.agent_call.is_some())
    .collect::<Vec<_>>();
    let workers = if let Some(id) = worker_id {
        if workers.is_empty() {
            return Err(format!(
                "worker {id} was not found in workflow run {}",
                run.id
            ));
        }
        serde_json::to_value(workers)
    } else {
        serde_json::to_value(
            workers
                .into_iter()
                .map(|entry| {
                    let call = entry.agent_call.expect("filtered worker entry");
                    swage_protocol::client::workflow::WorkflowWorkerActivity {
                        id: entry.id,
                        seq: entry.seq,
                        label: entry.label.as_deref().map(excerpt),
                        status: entry.status,
                        agent_definition_id: call.agent_definition_id.as_deref().map(excerpt),
                        liveness: call.liveness,
                    }
                })
                .collect::<Vec<_>>(),
        )
    }
    .map_err(|error| error.to_string())?;
    Ok(json!({
        "workers": workers,
        "worker_count": worker_count,
        "active_worker_count": active_worker_count,
        "oldest_active_worker_id": oldest_active_worker_id,
        "next_before_worker_seq": next_before_worker_seq,
        "holds": holds,
        "open_hold_count": open_hold_count,
        "awaited_event_kinds": waiting_for,
        "timer_wake_at": run.timer_wake_at.filter(|_| !ended),
        "run_id": run.id,
        "script_name": run.script_name.as_deref().map(excerpt),
        "carrying_skill": run.carrying_skill.as_deref().map(excerpt),
        "task": run.task.as_deref().map(excerpt),
        "state": run.state,
        "ended": ended,
        "wake_at": run.wake_at.map(|at| at.to_rfc3339()),
        "created_at": run.created_at.to_rfc3339(),
        "error_message": run.error_message.as_deref().map(excerpt),
        "pending_event_count": pending.len(),
        "latest_decision_seq": latest_decision.map(|event| event.seq),
        "next_before_event_seq": next_before,
        "pending_events": events,
    }))
}

/// The open runs of the caller's topic, or one named run in any state.
///
/// A run in another topic reads as absent rather than forbidden: the caller
/// has no way to know it exists, so naming it would be the disclosure.
pub async fn status_for_session(
    state: &AppState,
    session_id: Uuid,
    request: &WorkflowRunStatusRequest,
) -> Result<Value, String> {
    let session = state
        .storage
        .get_session(session_id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("session {session_id} was not found"))?;

    let runs = match request.run_id {
        Some(run_id) => {
            let record = state
                .storage
                .get_workflow_run(run_id)
                .await
                .map_err(|error| error.to_string())?
                .filter(|record| record.topic_id == session.topic_id)
                .ok_or_else(|| format!("workflow run {run_id} was not found"))?;
            vec![record]
        }
        None => state
            .storage
            .list_workflow_runs(session.topic_id)
            .await
            .map_err(|error| error.to_string())?
            .into_iter()
            .filter(|record| !never_goes_on(record))
            .collect(),
    };

    let mut values = Vec::with_capacity(runs.len());
    for run in &runs {
        values.push(run_value(state, run, request, session_id).await?);
    }
    let (ended_runs, more) = endings(state, session.topic_id, session_id).await?;
    Ok(json!({ "runs": values, "ended_runs": ended_runs, "more_ended_runs": more }))
}

pub(super) async fn endings(
    state: &AppState,
    topic_id: Uuid,
    session_id: Uuid,
) -> Result<
    (
        Vec<swage_protocol::client::workflow::WorkflowRunEndingNotice>,
        bool,
    ),
    String,
> {
    let mut ended = state
        .storage
        .list_unacknowledged_workflow_runs(topic_id, &format!("lead:{session_id}"), 101)
        .await
        .map_err(|error| error.to_string())?;
    let more = ended.len() > 100;
    ended.truncate(100);
    let ended_runs = ended
        .into_iter()
        .map(crate::workflow::ending_notice)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.message().to_owned())?;
    Ok((ended_runs, more))
}

fn parse_run_id(field: Option<&Value>) -> Result<Option<Uuid>, ToolError> {
    match field {
        None | Some(Value::Null) => Ok(None),
        // A blank run_id at the tool boundary selects the open listing.
        Some(Value::String(text)) if text.trim().is_empty() => Ok(None),
        Some(value) => value
            .as_str()
            .and_then(|text| Uuid::parse_str(text.trim()).ok())
            .map(Some)
            .ok_or_else(|| ToolError::InvalidParameters {
                name: WORKFLOW_RUN_STATUS_TOOL.into(),
                message:
                    "`run_id` must be a workflow run UUID. Use the `id` returned by `workflow_run` \
                          or omit `run_id` to list runs"
                        .into(),
            }),
    }
}

pub struct WorkflowRunStatusTool;

#[async_trait]
impl Tool for WorkflowRunStatusTool {
    fn effect(&self, params: &Value) -> swage_tool::session_policy::CallEffect {
        if params["acknowledge_run_ids"].is_null() {
            swage_tool::session_policy::CallEffect::Observe
        } else {
            swage_tool::session_policy::CallEffect::Act
        }
    }

    fn name(&self) -> &str {
        WORKFLOW_RUN_STATUS_TOOL
    }

    fn description(&self) -> &str {
        "Check the workflow runs in this session's topic: how each is getting on, and what \
         waits for an answer from you.\n\n\
         A run waits for an answer in two ways:\n\
         - An open hold is in `holds`. `workflow_hold` answers it, as yourself, and shows \
         in full one given here with `details_omitted`.\n\
         - A question of the script's own is a `decision.needed` event in \
         `pending_events`. `run_event_post` answers it, and sends any other event the \
         script asks for. Give `latest_decision_seq` as `event_seq` to read the latest \
         unanswered one whole.\n\
         `workflow` stops a run when the person asks, or resumes an interrupted one. These \
         three may not be among your tools. To have one, name it, as in \
         `tool:workflow_hold`, in the `needs` of a call that takes it, such as one of \
         `shell`, and then call it. The person can also answer on the run's page.\n\n\
         Each run shows its five newest pending events, up to five open holds and its five \
         most recent workers, with the whole numbers in `pending_event_count`, \
         `open_hold_count`, `worker_count` and `active_worker_count`. Reading changes none \
         of them. `event_seq`, `before_event_seq`, `worker_id` and `before_worker_seq` \
         each need `run_id`, and only one can be given in a call.\n\n\
         `ended_runs` holds up to 100 endings this session has yet to acknowledge, and \
         `more_ended_runs` says whether there are more. An ending also reaches the \
         conversation that started the run by itself, so there is no need to poll for one. \
         An open decision still needs its answer."
    }

    fn parameters(&self) -> Value {
        let mut schema = swage_protocol::client::workflow::WorkflowRunStatusRequest::json_schema();
        schema["properties"]["run_id"]["description"] = json!(
            "One run in any state, by the `id` `workflow_run` gave or the `run_id` of a listing. Leave out for every running, parked and interrupted run. A run in another topic reads as missing."
        );
        schema["properties"]["event_seq"]["description"] = json!(
            "The `seq` of a pending event, or `latest_decision_seq`, to read that event alone and whole, as where a summary has `payload_omitted`. One already delivered returns an error."
        );
        schema["properties"]["before_event_seq"]["description"] = json!(
            "The run's `next_before_event_seq`, to read older pending events. Null there means there are none."
        );
        schema["properties"]["before_worker_seq"]["description"] = json!(
            "The run's `next_before_worker_seq`, to read older workers. Null there means there are none."
        );
        schema["properties"]["worker_id"]["description"] = json!(
            "The `id` of one of the run's `workers`, or its `oldest_active_worker_id`, to read that worker's full journal entry, with its request and any result."
        );
        schema["properties"]["acknowledge_run_ids"]["description"] = json!(
            "Up to 100 `run_id` values from `ended_runs` that you have dealt with, to take off that list from this response on. The runs can still be read by `run_id`."
        );
        schema
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    fn validate_call(&self, params: &Value) -> Result<(), ToolError> {
        let run_id = parse_run_id(params.get("run_id"))?;
        let mut selected = false;
        for key in [
            "worker_id",
            "before_worker_seq",
            "event_seq",
            "before_event_seq",
        ] {
            if params.get(key).is_none_or(Value::is_null) {
                continue;
            }
            if run_id.is_none() || selected {
                return Err(ToolError::InvalidParameters {
                    name: WORKFLOW_RUN_STATUS_TOOL.into(),
                    message: if selected {
                        "worker_id, before_worker_seq, event_seq and before_event_seq are mutually exclusive".into()
                    } else {
                        format!("{key} requires run_id")
                    },
                });
            }
            selected = true;
        }
        Ok(())
    }

    async fn execute(&self, mut params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        self.validate_call(&params)?;
        let invalid = |message: String| ToolError::InvalidParameters {
            name: WORKFLOW_RUN_STATUS_TOOL.into(),
            message,
        };
        let run_id = params
            .as_object_mut()
            .and_then(|params| params.remove("run_id"));
        let run_id = parse_run_id(run_id.as_ref())?;
        let mut request: WorkflowRunStatusRequest =
            serde_json::from_value(params).map_err(|error| invalid(error.to_string()))?;
        request.run_id = run_id;
        let session_id =
            Uuid::parse_str(ctx.session_id()).map_err(|error| invalid(error.to_string()))?;
        let state = ctx
            .as_any()
            .downcast_ref::<GatewayToolContext>()
            .and_then(GatewayToolContext::app_state)
            .ok_or_else(|| ToolError::ExecutionFailed {
                name: WORKFLOW_RUN_STATUS_TOOL.into(),
                message: format!("{WORKFLOW_RUN_STATUS_TOOL} requires gateway execution"),
            })?;
        if let Some(ids) = &request.acknowledge_run_ids {
            if ids.len() > 100 {
                return Err(invalid(
                    "at most 100 endings can be acknowledged together".into(),
                ));
            }
            let session = state
                .storage
                .get_session(session_id)
                .await
                .map_err(|error| invalid(error.to_string()))?
                .ok_or_else(|| invalid("session was not found".into()))?;
            state
                .storage
                .acknowledge_workflow_runs(session.topic_id, &format!("lead:{session_id}"), ids)
                .await
                .map_err(|error| invalid(error.to_string()))?;
        }
        status_for_session(state, session_id, &request)
            .await
            .map_err(|message| ToolError::ExecutionFailed {
                name: WORKFLOW_RUN_STATUS_TOOL.into(),
                message,
            })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::state::AppState;
    use swage_storage::{
        NewSession, NewTopic, NewWorkflowRun, NewWorkflowRunEvent, SessionStore, SqliteStorage,
        Storage, TopicStore, WorkflowStore,
    };
    use swage_tool::context::MockToolContext;

    #[test]
    fn each_parameter_of_the_wire_request_is_described_to_the_agent() {
        let schema = WorkflowRunStatusTool.parameters();
        for (parameter, spec) in schema["properties"].as_object().expect("properties") {
            assert!(
                spec["description"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty()),
                "{parameter} is described"
            );
        }
    }

    #[tokio::test]
    async fn malformed_run_id_explains_what_to_pass_through_dispatch() {
        let dispatcher =
            crate::tool::ToolDispatcher::allow_all(vec![
                Arc::new(crate::tool::workflows::INSPECT) as Arc<dyn Tool>
            ]);
        let context = MockToolContext::new("gateway", Uuid::new_v4().to_string());
        let error = dispatcher
            .dispatch(
                WORKFLOW_RUN_STATUS_TOOL,
                json!({"run_id": "publish-preview"}),
                &context,
                "gateway",
            )
            .await
            .expect_err("a workflow name is not a run id");

        assert_eq!(
            error.execution(),
            swage_protocol::client::conversation::ToolExecution::refused()
        );
        let message = swage_agent::agent::format_tool_error_for_model(&error);
        assert!(
            message.contains("`run_id` must be a workflow run UUID"),
            "{message}"
        );
        assert!(
            message.contains("`id` returned by `workflow_run`"),
            "{message}"
        );
        assert!(message.contains("omit `run_id`"), "{message}");
    }

    #[test]
    fn a_worker_read_must_name_its_run() {
        let worker_id = Uuid::new_v4();
        for run_id in [Value::Null, json!("  ")] {
            assert!(
                WorkflowRunStatusTool
                    .validate_call(&json!({"run_id":run_id,"worker_id":worker_id}))
                    .is_err()
            );
        }
    }

    fn context_for(
        state: AppState,
        storage: Arc<SqliteStorage>,
        session_id: Uuid,
    ) -> GatewayToolContext {
        let base = MockToolContext::new("gateway", session_id.to_string());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        GatewayToolContext::new(&base, tx, storage as Arc<dyn Storage>).with_app_state(Some(state))
    }

    async fn run_in(storage: &SqliteStorage, topic_id: Uuid, name: &str) -> Uuid {
        storage
            .create_workflow_run(NewWorkflowRun {
                inline_workflow_name: Some(name.into()),
                source: Some("return null;".into()),
                source_hash: "hash".into(),
                budget: Value::Null,
                ..swage_storage::fixtures::new_workflow_run(topic_id)
            })
            .await
            .expect("run")
            .id
    }

    async fn session_in(storage: &SqliteStorage, topic_id: Uuid) -> Uuid {
        storage
            .create_session(NewSession {
                ..swage_storage::fixtures::new_session(topic_id)
            })
            .await
            .expect("session")
            .id
    }

    async fn post(storage: &SqliteStorage, run_id: Uuid, kind: &str, payload: Value) {
        storage
            .create_workflow_run_event(NewWorkflowRunEvent {
                run_id,
                journal_entry_id: Uuid::new_v4(),
                kind: kind.into(),
                payload,
                source_surface: "script".into(),
                source_agent_id: None,
                source_session_id: None,
                source_turn_id: None,
            })
            .await
            .expect("event");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lead_sees_open_runs_with_the_decisions_they_await_and_not_ended_ones() {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let holding = run_in(&storage, topic.id, "build-verify").await;
        post(
            &storage,
            holding,
            "decision.needed",
            json!({"stage": "restate", "nonce": "restate-1", "options": ["accept", "correct", "kill"]}),
        )
        .await;
        let ended = run_in(&storage, topic.id, "docs-update").await;
        storage
            .update_workflow_run_state(ended, "completed", None, None, None)
            .await
            .expect("end the run");
        let session = session_in(&storage, topic.id).await;
        let context = context_for(
            crate::test_support::state(Arc::clone(&storage)),
            Arc::clone(&storage),
            session,
        );

        let result = WorkflowRunStatusTool
            .execute(json!({}), &context)
            .await
            .expect("status");
        let runs = result["runs"].as_array().expect("runs");
        assert_eq!(runs.len(), 1, "an ended run is not open: {result}");
        assert_eq!(runs[0]["run_id"], json!(holding));
        assert_eq!(runs[0]["state"], "running");
        assert_eq!(runs[0]["ended"], false);
        assert_eq!(runs[0]["pending_events"][0]["kind"], "decision.needed");
        assert_eq!(
            runs[0]["pending_events"][0]["payload"]["nonce"],
            "restate-1"
        );

        assert_eq!(
            result["ended_runs"][0]["run_id"],
            json!(ended),
            "unseen endings accompany the open listing"
        );
        let again = WorkflowRunStatusTool
            .execute(json!({}), &context)
            .await
            .expect("unacknowledged read");
        assert_eq!(
            again["ended_runs"], result["ended_runs"],
            "reading alone must not acknowledge an ending"
        );
        let acknowledged = WorkflowRunStatusTool
            .execute(json!({"acknowledge_run_ids": [ended]}), &context)
            .await
            .expect("acknowledge");
        assert_eq!(
            acknowledged["ended_runs"],
            json!([]),
            "durable acknowledgement consumes the notice"
        );

        let one = WorkflowRunStatusTool
            .execute(json!({"run_id": ended.to_string()}), &context)
            .await
            .expect("named run");
        assert_eq!(one["runs"][0]["ended"], true);
        assert_eq!(one["runs"][0]["state"], "completed");

        // A model that sends the optional field as "" gets the listing, not
        // a parameter error it will retry forever.
        let blank = WorkflowRunStatusTool
            .execute(json!({"run_id": "  "}), &context)
            .await
            .expect("blank run_id lists");
        assert_eq!(blank["runs"].as_array().map(Vec::len), Some(1));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reports_are_bounded_and_a_buried_decision_can_be_read_in_full() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let run = run_in(&storage, topic.id, "sweep").await;
        let session = session_in(&storage, topic.id).await;
        let context = context_for(
            crate::test_support::state(storage.clone()),
            storage.clone(),
            session,
        );
        let question =
            json!({"nonce":"triage-1", "content":{"findings":["evidence".repeat(4096)]}});
        post(&storage, run, "decision.needed", question.clone()).await;
        for index in 0..7 {
            post(
                &storage,
                run,
                "worker.report",
                json!({"index":index, "result":"report body".repeat(4096)}),
            )
            .await;
        }
        storage
            .create_workflow_run_hold(swage_storage::NewWorkflowRunHold {
                run_id: run,
                journal_entry_id: Uuid::new_v4(),
                content: "hold body".repeat(4096),
                verdicts: vec!["yes".into()],
            })
            .await
            .unwrap();

        for args in [json!({}), json!({"run_id":run})] {
            let status = WorkflowRunStatusTool.execute(args, &context).await.unwrap();
            let row = &status["runs"][0];
            assert_eq!(row["open_hold_count"], 1);
            assert_eq!(row["holds"][0]["details_omitted"], true);
            assert_eq!(row["pending_event_count"], 8);
            assert_eq!(row["latest_decision_seq"], 1);
            assert_eq!(row["pending_events"].as_array().unwrap().len(), 5);
            assert_eq!(row["next_before_event_seq"], 4);
            assert!(status.to_string().len() < 4096);
        }
        let older = WorkflowRunStatusTool
            .execute(json!({"run_id":run, "before_event_seq":4}), &context)
            .await
            .unwrap();
        let row = &older["runs"][0];
        assert!(row["next_before_event_seq"].is_null());
        assert_eq!(row["pending_events"].as_array().unwrap().len(), 3);
        assert_eq!(row["pending_events"][2]["payload_omitted"], true);
        assert!(older.to_string().len() < 4096);

        for seq in [1, 8] {
            let selected = WorkflowRunStatusTool
                .execute(json!({"run_id":run, "event_seq":seq}), &context)
                .await
                .unwrap();
            let events = selected["runs"][0]["pending_events"].as_array().unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0]["seq"], seq);
            if seq == 1 {
                assert_eq!(events[0]["payload"], question);
                assert!(!selected.to_string().contains("report body"));
            } else {
                assert_eq!(events[0]["payload"]["index"], 6);
                assert!(!selected.to_string().contains("evidence"));
            }
        }
        storage
            .mark_workflow_run_events_delivered(run, 1, 10)
            .await
            .unwrap();
        assert!(
            WorkflowRunStatusTool
                .execute(json!({"run_id":run, "event_seq":1}), &context)
                .await
                .is_err()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_long_run_reports_progress_without_repeating_its_worker_history() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let run = run_in(&storage, topic.id, "grounding").await;
        let session = session_in(&storage, topic.id).await;
        let context = context_for(
            crate::test_support::state(storage.clone()),
            storage.clone(),
            session,
        );
        let intent = |seq, request: Value| swage_storage::NewWorkflowJournalIntent {
            run_id: run,
            seq,
            kind: "agent_call".into(),
            args_hash: swage_workflow::journal_args_hash(&request),
            request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        };
        // An old, outstanding call, a long stretch of completed work, a
        // failed call, and a refusal that never dispatched a worker.
        let oldest = storage
            .create_workflow_journal_intent(intent(0, json!({"label":"first"})))
            .await
            .unwrap();
        for index in 1..499 {
            let entry = storage
                .create_workflow_journal_intent(intent(
                    index * 2,
                    json!({"label": format!("candidate {index}")}),
                ))
                .await
                .unwrap();
            storage
                .complete_workflow_journal_entry(
                    entry.id,
                    json!({
                        "output": format!("private result {index}"),
                        "usage":{"availability":"known","input_tokens":1,"output_tokens":1}
                    }),
                )
                .await
                .unwrap();
        }
        storage
            .create_failed_workflow_journal_entry(intent(998, json!({})), "failed")
            .await
            .unwrap();
        storage
            .create_failed_workflow_journal_entry(
                intent(999, json!({"admission_refused":true})),
                "refused",
            )
            .await
            .unwrap();
        post(&storage, run, "worker.report", json!("done")).await;
        for args in [
            json!({}),
            json!({"run_id":run}),
            json!({"run_id":run, "event_seq":1}),
            json!({"run_id":run,"before_event_seq":2}),
        ] {
            let status = WorkflowRunStatusTool.execute(args, &context).await.unwrap();
            let row = &status["runs"][0];
            assert_eq!(row["worker_count"], 500);
            assert_eq!(row["active_worker_count"], 1);
            assert_eq!(row["oldest_active_worker_id"], json!(oldest.id));
            assert_eq!(row["workers"].as_array().unwrap().len(), 5);
            assert_eq!(row["workers"][4]["status"], "failed");
            assert_eq!(row["next_before_worker_seq"], 990);
            assert!(status.to_string().len() < 4096);
            assert!(!status.to_string().contains("private result"));
        }
        // Inserting newer workers must not shift the next page.
        for seq in 1000..1010 {
            storage
                .create_workflow_journal_intent(intent(seq, json!({})))
                .await
                .unwrap();
        }
        let next = WorkflowRunStatusTool
            .execute(json!({"run_id":run,"before_worker_seq":990}), &context)
            .await
            .unwrap();
        let row = &next["runs"][0];
        assert_eq!(row["active_worker_count"], 11);
        assert_eq!(row["next_before_worker_seq"], 980);
        assert_eq!(row["workers"][4]["seq"], 988);

        let last = WorkflowRunStatusTool
            .execute(json!({"run_id":run,"before_worker_seq":10}), &context)
            .await
            .unwrap();
        let row = &last["runs"][0];
        assert!(row["next_before_worker_seq"].is_null());
        assert_eq!(row["workers"][0]["id"], json!(oldest.id));
        let selected = WorkflowRunStatusTool
            .execute(
                json!({"run_id":run,"worker_id":row["workers"][1]["id"]}),
                &context,
            )
            .await
            .unwrap();
        let row = &selected["runs"][0];
        assert_eq!(row["worker_count"], 510);
        assert!(row["next_before_worker_seq"].is_null());
        assert_eq!(row["workers"].as_array().unwrap().len(), 1);
        assert_eq!(row["workers"][0]["result"]["output"], "private result 1");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_that_can_never_go_on_asks_for_no_answer() {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let run_id = run_in(&storage, topic.id, "stranded").await;
        let session_id = session_in(&storage, topic.id).await;
        post(
            &storage,
            run_id,
            "decision.needed",
            json!({"nonce": "n", "content": "Ship?", "options": ["ship"]}),
        )
        .await;
        storage
            .update_workflow_run_state(run_id, "interrupted", None, None, None)
            .await
            .expect("interrupt");
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let status = async |run_id| {
            let request = WorkflowRunStatusRequest {
                run_id,
                ..Default::default()
            };
            status_for_session(&state, session_id, &request)
                .await
                .expect("status")
        };
        let resumable = status(None).await["runs"][0].clone();
        assert_eq!(resumable["ended"], false);
        assert!(!resumable["latest_decision_seq"].is_null());

        storage
            .set_workflow_run_terminal_account(
                run_id,
                json!({"ending": {"ending": "interrupted_without_resume"}}),
            )
            .await
            .expect("the run cannot resume");
        // It is told of among the endings, not listed as open, and can still
        // be read by name.
        let listing = status(None).await;
        assert_eq!(listing["runs"], json!([]));
        assert_eq!(listing["ended_runs"][0]["run_id"], json!(run_id));
        assert_eq!(listing["ended_runs"][0]["state"], "interrupted");
        let stranded = status(Some(run_id)).await["runs"][0].clone();
        assert_eq!(stranded["state"], "interrupted");
        assert_eq!(stranded["ended"], true);
        assert!(stranded["latest_decision_seq"].is_null());
        assert_eq!(stranded["pending_events"], json!([]));

        // Dealt with, it is told of no more, until it is set going again and
        // comes to an ending of its own.
        let consumer = format!("lead:{session_id}");
        storage
            .acknowledge_workflow_runs(topic.id, &consumer, &[run_id])
            .await
            .expect("acknowledge");
        assert_eq!(status(None).await["ended_runs"], json!([]));
        assert!(
            storage
                .try_transition_workflow_run_state(run_id, "interrupted", "running")
                .await
                .expect("set going again")
        );
        storage
            .update_workflow_run_state(run_id, "failed", None, None, None)
            .await
            .expect("fail");
        assert_eq!(status(None).await["ended_runs"][0]["state"], "failed");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_question_stops_being_suggested_once_the_script_has_taken_its_answer() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let run = run_in(&storage, topic.id, "build-verify").await;
        let session = session_in(&storage, topic.id).await;
        let context = context_for(
            crate::test_support::state(storage.clone()),
            storage.clone(),
            session,
        );
        let entry = async |seq, kind: &str| {
            let request = json!({"kinds":["decision.answer"]});
            storage
                .create_workflow_journal_intent(swage_storage::NewWorkflowJournalIntent {
                    run_id: run,
                    seq,
                    kind: kind.into(),
                    args_hash: swage_workflow::journal_args_hash(&request),
                    request,
                    effect_kind: None,
                    idempotency_key: None,
                    target_kind: None,
                })
                .await
                .unwrap()
                .id
        };
        let settle = async |id| {
            storage
                .complete_workflow_journal_entry(id, Value::Null)
                .await
                .unwrap()
        };
        let event = async |journal_entry_id, surface: &str, kind: &str, payload: Value| {
            storage
                .create_workflow_run_event(NewWorkflowRunEvent {
                    run_id: run,
                    journal_entry_id,
                    kind: kind.into(),
                    payload,
                    source_surface: surface.into(),
                    source_agent_id: None,
                    source_session_id: None,
                    source_turn_id: None,
                })
                .await
                .unwrap()
                .seq
        };
        let row = async || {
            let status = WorkflowRunStatusTool
                .execute(json!({"run_id":run}), &context)
                .await
                .unwrap();
            status["runs"][0].clone()
        };

        let asked = entry(1, "event").await;
        let question = event(
            asked,
            "script",
            "decision.needed",
            json!({"stage":"triage","nonce":"triage-1","content":"Land it?","options":["land","park"]}),
        )
        .await;
        settle(asked).await;
        assert_eq!(row().await["latest_decision_seq"], question);

        // Neither an answer still queued nor one the script passes over
        // settles the question.
        for (seq, payload) in [
            (2, json!({"nonce":"triage-1","verdict":"ship"})),
            (3, json!({"nonce":"triage-1","verdict":"land","note":7})),
            (4, json!({"nonce":"another","verdict":"land"})),
        ] {
            let answer = event(Uuid::new_v4(), "agent", "decision.answer", payload).await;
            let waiting = entry(seq, "await_event").await;
            storage
                .mark_workflow_run_event_delivered(run, answer, seq)
                .await
                .unwrap();
            settle(waiting).await;
            assert_eq!(row().await["latest_decision_seq"], question);
        }
        let answer = event(
            Uuid::new_v4(),
            "agent",
            "decision.answer",
            json!({"nonce":"triage-1","verdict":"land","note":null}),
        )
        .await;
        let queued = row().await;
        assert_eq!(queued["latest_decision_seq"], question);
        assert_eq!(
            storage.workflow_run_standing(run).await.unwrap(),
            Some(("running".into(), 1, false))
        );

        let waiting = entry(5, "await_event").await;
        storage
            .mark_workflow_run_event_delivered(run, answer, 5)
            .await
            .unwrap();
        settle(waiting).await;
        let taken = row().await;
        assert!(taken["latest_decision_seq"].is_null(), "{taken}");
        assert_eq!(
            storage.workflow_run_standing(run).await.unwrap(),
            Some(("running".into(), 0, false))
        );
        // The script has yet to retire its question, which is still there
        // to read and says it needs nothing more.
        let events = taken["pending_events"].as_array().unwrap();
        let listed = events.iter().find(|row| row["seq"] == question).unwrap();
        assert_eq!(listed["answered"], true, "{taken}");
        let read = WorkflowRunStatusTool
            .execute(json!({"run_id":run,"event_seq":question}), &context)
            .await
            .unwrap();
        assert_eq!(read["runs"][0]["pending_events"][0]["answered"], true);

        let next = entry(6, "event").await;
        let fresh = event(
            next,
            "script",
            "decision.needed",
            json!({"nonce":"triage-2","content":"And now?","options":["land","park"]}),
        )
        .await;
        settle(next).await;
        let again = row().await;
        assert_eq!(again["latest_decision_seq"], fresh);
        assert_eq!(again["pending_events"][0]["answered"], false);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_ended_run_asks_for_nothing() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let session = session_in(&storage, topic.id).await;
        let context = context_for(
            crate::test_support::state(storage.clone()),
            storage.clone(),
            session,
        );
        for ending in ["completed", "failed", "cancelled"] {
            let run = run_in(&storage, topic.id, "build-verify").await;
            post(
                &storage,
                run,
                "decision.needed",
                json!({"nonce":"land-1","options":["land","park"]}),
            )
            .await;
            post(&storage, run, "build.report", json!({"built": 3})).await;
            let request = json!({"kinds":["decision.answer"]});
            storage
                .create_workflow_journal_intent(swage_storage::NewWorkflowJournalIntent {
                    run_id: run,
                    seq: 1,
                    kind: "await_event".into(),
                    args_hash: swage_workflow::journal_args_hash(&request),
                    request,
                    effect_kind: None,
                    idempotency_key: None,
                    target_kind: None,
                })
                .await
                .unwrap();
            let row = async || {
                WorkflowRunStatusTool
                    .execute(json!({"run_id": run}), &context)
                    .await
                    .unwrap()["runs"][0]
                    .clone()
            };
            let open = row().await;
            assert_eq!(open["latest_decision_seq"], 1);
            assert_eq!(open["pending_event_count"], 2);

            storage
                .update_workflow_run_state(run, ending, None, None, None)
                .await
                .unwrap();
            let ended = row().await;
            assert!(ended["latest_decision_seq"].is_null(), "{ended}");
            assert_eq!(ended["awaited_event_kinds"], json!([]), "{ended}");
            assert_eq!(ended["pending_event_count"], 1, "{ended}");
            assert_eq!(ended["pending_events"][0]["kind"], "build.report");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_interrupted_run_has_no_worker_at_work() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let run = run_in(&storage, topic.id, "sweep").await;
        let session = session_in(&storage, topic.id).await;
        let context = context_for(
            crate::test_support::state(storage.clone()),
            storage.clone(),
            session,
        );
        let request = json!({"label":"reader"});
        storage
            .create_workflow_journal_intent(swage_storage::NewWorkflowJournalIntent {
                run_id: run,
                seq: 1,
                kind: "agent_call".into(),
                args_hash: swage_workflow::journal_args_hash(&request),
                request,
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
            .unwrap();
        for (state, active) in [("running", 1), ("parked", 1), ("interrupted", 0)] {
            storage
                .update_workflow_run_state(run, state, None, None, None)
                .await
                .unwrap();
            let status = WorkflowRunStatusTool
                .execute(json!({"run_id":run}), &context)
                .await
                .unwrap();
            let row = &status["runs"][0];
            assert_eq!(row["worker_count"], 1, "{state}");
            assert_eq!(row["active_worker_count"], active, "{state}");
            assert_eq!(row["oldest_active_worker_id"].is_null(), active == 0);
        }
    }

    #[test]
    fn detail_and_page_selectors_need_one_run_and_cannot_be_combined() {
        for args in [
            json!({"before_worker_seq": 7}),
            json!({"before_worker_seq": 7, "run_id":" "}),
            json!({"before_worker_seq":7, "run_id":Uuid::new_v4(), "worker_id":Uuid::new_v4()}),
            json!({"before_worker_seq":7, "run_id":Uuid::new_v4(), "event_seq":1}),
            json!({"before_worker_seq":7, "run_id":Uuid::new_v4(), "before_event_seq":10}),
            json!({"event_seq": 1}),
            json!({"before_event_seq": 10, "run_id":" "}),
            json!({"event_seq":1, "run_id":Uuid::new_v4(), "worker_id":Uuid::new_v4()}),
            json!({"event_seq":1, "run_id":Uuid::new_v4(), "before_event_seq":10}),
        ] {
            assert!(WorkflowRunStatusTool.validate_call(&args).is_err());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_in_another_topic_reads_as_absent() {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let mine = storage.general_scope().await.expect("topic");
        let theirs = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "theirs".into(),
                slug: swage_storage::TopicSlug::new("theirs").expect("slug"),
            },
        )
        .await
        .expect("other topic");
        let foreign = run_in(&storage, theirs.id, "build-verify").await;
        post(&storage, foreign, "decision.needed", json!({"nonce": "x"})).await;
        let session = session_in(&storage, mine.id).await;
        let context = context_for(
            crate::test_support::state(Arc::clone(&storage)),
            Arc::clone(&storage),
            session,
        );

        let listed = WorkflowRunStatusTool
            .execute(json!({}), &context)
            .await
            .expect("status");
        assert_eq!(listed["runs"].as_array().map(Vec::len), Some(0));
        let error = WorkflowRunStatusTool
            .execute(
                json!({"run_id": foreign, "before_worker_seq": 10}),
                &context,
            )
            .await
            .expect_err("foreign worker page");
        assert!(error.to_string().contains("was not found"), "{error}");
        let error = WorkflowRunStatusTool
            .execute(json!({"run_id": foreign, "event_seq": 1}), &context)
            .await
            .expect_err("foreign event");
        assert!(error.to_string().contains("was not found"), "{error}");
        let error = WorkflowRunStatusTool
            .execute(json!({"run_id": foreign.to_string()}), &context)
            .await
            .expect_err("foreign run");
        assert!(error.to_string().contains("was not found"), "{error}");
    }
}
