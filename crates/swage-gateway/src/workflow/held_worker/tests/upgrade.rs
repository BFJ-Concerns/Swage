//! Parked workflows taken through two wakes, so the second wake must
//! replay the work on both sides of the upgrade.

use std::sync::Arc;

use axum::extract::State;
use serde_json::{Value, json};
use swage_protocol::client::workflow::PostWorkflowRunEventRequest;
use swage_storage::{SqliteStorage, WorkflowStore};
use swage_workflow::journal_args_hash;
use uuid::Uuid;

use crate::error::{Json, Path};
use crate::state::AppState;
use crate::workflow::run_event::post_run_event;
use crate::workflow::start::source_hash;
use crate::workflow::test_support::{
    ScriptedRecordingProvider, fallback_test_config, scripted_text_output,
    wait_for_active_workflow_run_release, wait_for_run_state,
};

const V03: &str = include_str!("../../../../../swage-storage/src/sqlite/release_steps/0.3.0.sql");
const V04: &str = include_str!("../../../../../swage-storage/src/sqlite/release_steps/0.4.0.sql");

// Both releases made these requests. The stored examples omit served_family
// as 0.3.0 did. A refused opening or briefing change took no position.
fn journal(name: &str) -> Vec<Value> {
    let mut journals: std::collections::HashMap<String, Vec<Value>> =
        serde_json::from_str(include_str!("parked.json")).expect("release journals");
    journals.remove(name).expect("journal")
}

fn completed(kind: &str, request: Value, result: Value) -> Value {
    json!({
        "id": Uuid::new_v4(), "kind": kind, "status": "completed",
        "args_hash": journal_args_hash(&request), "request": request, "result": result,
    })
}

fn recorded_answer(prompt: &str) -> Value {
    completed(
        "agent_call",
        json!({"prompt": prompt, "model": null, "schema": null, "max_attempts": 3, "label": null}),
        json!({
            "output": "recorded",
            "usage": {"availability": "known", "input_tokens": 1, "output_tokens": 1},
            "served_model": "pinned",
        }),
    )
}

fn parked_run(
    schema: &str,
    source: &str,
    journal: &[Value],
) -> (tempfile::TempDir, Arc<SqliteStorage>, Uuid) {
    let directory = tempfile::tempdir().expect("data root");
    let path = directory.path().join("swage.db");
    let conn = rusqlite::Connection::open(&path).expect("release store");
    conn.execute_batch(schema).expect("release schema");
    let now = "2026-12-24T00:00:00Z";
    let topic = Uuid::new_v4().to_string();
    let run = Uuid::new_v4();
    conn.execute(
        "INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
         VALUES (?1, 'General', 'general', 1, ?2, ?2)",
        rusqlite::params![topic, now],
    )
    .expect("topic");
    let models = json!({
        "roles": {},
        "catalogue_scope": {"topic_id": topic, "agent_id": null},
        "inherited": null,
        "graph_step": null
    });
    conn.execute(
        "INSERT INTO workflow_runs
            (id, topic_id, source, source_hash, args_json, budget_json, state, engine_version,
             created_at, dispatch_bound_agent_ids_json, dispatch_bound_task_definition_ids_json,
             models_json, wake_at)
         VALUES (?1, ?2, ?3, ?4, 'null', '{}', 'parked', 'v8-15.0.245.2-rusty',
                 ?5, '[]', '[]', ?6, '2126-12-04T05:49:42Z')",
        rusqlite::params![
            run.to_string(),
            topic,
            source,
            source_hash(source),
            now,
            models.to_string()
        ],
    )
    .expect("run");
    for (seq, entry) in (0_i64..).zip(journal) {
        // A continuation checks the session's working directory before
        // matching the recorded turn. These workers had no placement.
        if let Some(id) = entry["result"]["session_id"].as_str() {
            conn.execute(
                "INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at,
                                       selected_model_id, origin_kind, origin_source_id)
                 VALUES (?1, ?2, '__workflow_ephemeral__', ?3, ?3, 'pinned', 'workflow_worker', ?4)",
                rusqlite::params![id, topic, now, run.to_string()],
            )
            .expect("worker session");
            conn.execute(
                "INSERT INTO threads (id, session_id, agent_id, created_at, updated_at)
                 VALUES (?1, ?2, '__workflow_ephemeral__', ?3, ?3)",
                rusqlite::params![entry["result"]["thread_id"].as_str(), id, now],
            )
            .expect("worker thread");
        }
        let status = entry["status"].as_str().expect("status");
        conn.execute(
            "INSERT INTO workflow_journal
                (run_id, seq, kind, id, args_hash, request_json, result_json, error_message,
                 status, started_at, completed_at, completed_order)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            rusqlite::params![
                run.to_string(),
                seq,
                entry["kind"].as_str(),
                entry["id"].as_str(),
                entry["args_hash"].as_str(),
                entry["request"].to_string(),
                entry.get("result").map(Value::to_string),
                entry["error_message"].as_str(),
                status,
                now,
                (status != "started").then_some(now),
                (status != "started").then_some(seq + 1),
            ],
        )
        .expect("journal entry");
    }
    drop(conn);
    (
        directory,
        Arc::new(SqliteStorage::open(&path).expect("upgrade store")),
        run,
    )
}

async fn wake(state: &AppState, id: Uuid, kind: &str) {
    let _ = Box::pin(post_run_event(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(id),
        Json(PostWorkflowRunEventRequest {
            kind: kind.into(),
            payload: Value::Null,
        }),
    ))
    .await
    .expect("wake run");
}

async fn check_replay(name: &str, source: &str, expected: Value) {
    check_release_replay(journal(name), source, &expected, &expected).await;
}

async fn check_release_replay(mut entries: Vec<Value>, source: &str, v03: &Value, v04: &Value) {
    check_parked(V03, source, &entries, v03).await;
    for entry in &mut entries {
        if entry["kind"] == "agent_call" && entry["status"] == "completed" {
            entry["result"]["served_family"] = Value::Null;
        }
    }
    check_parked(V04, source, &entries, v04).await;
}

async fn check_parked(schema: &str, source: &str, entries: &[Value], expected: &Value) {
    let (_directory, storage, id) = parked_run(schema, source, entries);
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(vec![scripted_text_output("new work")].into()),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        provider.clone(),
        fallback_test_config(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    wake(&state, id, "operator.continue").await;
    wait_for_run_state(&storage, id, "parked").await;
    wait_for_active_workflow_run_release(&state, id).await;
    let journal = storage
        .list_workflow_journal(id)
        .await
        .expect("extended journal");
    let fresh = journal
        .iter()
        .find(|entry| entry.request["prompt"] == "fresh")
        .expect("new turn");
    assert!(fresh.request["label"].is_null());
    wake(&state, id, "operator.finish").await;
    let run = wait_for_run_state(&storage, id, "completed").await;
    assert_eq!(run.final_output.as_ref(), Some(expected));
    assert_eq!(provider.requests.lock().expect("requests").len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_closes_replay_the_refusal_but_share_a_fresh_close() {
    let source = r#"
        async function finish(w) {
            const outcomes = await Promise.allSettled([close(w), close(w), close({...w})]);
            await close(w);
            return outcomes.map(x => x.status).join(",");
        }
        const w = await session();
        const recorded = await agent(await finish(w));
        await awaitEvent({kinds: ["operator.continue"]});
        const next = await session();
        const fresh = await send(next, "fresh");
        const closed = await finish(next);
        await awaitEvent({kinds: ["operator.finish"]});
        return [recorded, fresh, closed, w.closed, next.closed];
    "#;
    // Only the first close took a position. The following agent call
    // recorded what the script saw from all three concurrent attempts.
    let mut entries = journal("label");
    let worker = &entries[0]["result"]["worker_id"];
    entries[1] = completed(
        "worker",
        json!({"action": "close", "worker_id": worker, "closed_by": "script"}),
        json!({"worker_id": worker, "closed_by": "script"}),
    );
    entries.insert(2, recorded_answer("fulfilled,rejected,rejected"));
    let expected = json!([
        "recorded",
        "new work",
        "fulfilled,fulfilled,fulfilled",
        true,
        true
    ]);
    check_release_replay(entries, source, &expected, &expected).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_parked_through_0_4_replays_the_worker_data_used_in_a_later_call() {
    // The released 0.4.0 migration left the 0.3.0 journal unaltered.
    // A later success written by 0.4.0 means it resumed the run there.
    let source = r#"
        export const defaults = {label: "default"};
        const w = await session({label: null});
        await send(w, "first");
        let reason;
        try { await send(w, "try", {role: null}); }
        catch (e) { reason = e.message; }
        const review = await agent(JSON.stringify([w.answeredBy?.model, reason]), {label: null});
        await awaitEvent({kinds: ["operator.continue"]});
        const answer = await send(w, "fresh");
        await awaitEvent({kinds: ["operator.finish"]});
        return [review, answer, w.turns];
    "#;
    for (prompt, family) in [
        (r#"[null,"unknown send() option 'role'"]"#, None),
        (
            r#"["pinned","'role' is fixed when a worker is created; open a new worker instead of changing it mid-session"]"#,
            Some("gpt"),
        ),
    ] {
        let mut entries = journal("label");
        let mut review = recorded_answer(prompt);
        if let Some(family) = family {
            review["result"]["served_family"] = json!(family);
        }
        entries.insert(2, review);
        check_parked(V04, source, &entries, &json!(["recorded", "new work", 2])).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn replay_keeps_each_releases_worker_fields_and_role_refusal_until_the_wait() {
    let source = r#"
        export const defaults = {label: "default"};
        const w = await session({label: null});
        let reason;
        try { await send(w, "try", {role: null}); }
        catch (e) { reason = e.message; }
        await send(w, "first");
        const before = [Object.hasOwn(w, "answeredBy"), reason];
        await awaitEvent({kinds: ["operator.continue"]});
        const h = agentStart("fresh", {session: w.session, role: null, identity: true});
        const answer = await h.result;
        await awaitEvent({kinds: ["operator.finish"]});
        return [...before, answer.output, !!answer.answeredBy, !!h.answeredBy, !!w.answeredBy];
    "#;
    check_release_replay(
        journal("label"),
        source,
        &json!([false, "unknown send() option 'role'", "new work", true, true, true]),
        &json!([true, "'role' is fixed when a worker is created; open a new worker instead of changing it mid-session", "new work", true, true, true]),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cleared_label_stays_clear_on_fresh_work() {
    let source = r#"
        export const defaults = {label: "default"};
        const w = await session({label: null});
        const first = await send(w, "first");
        await awaitEvent({kinds: ["operator.continue"]});
        const next = await session({label: null});
        const outcome = [first, await send(next, "fresh")];
        await awaitEvent({kinds: ["operator.finish"]});
        return outcome;
    "#;
    check_replay("label", source, json!(["already paid", "new work"])).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_direct_first_turn_keeps_its_worker_across_both_wakes() {
    // With the pinned model explicit, the release made the same request
    // as the first send in the cleared-label journal.
    let source = r#"
        export const defaults = {label: "default"};
        const w = await session({label: null});
        const first = await agent("first", {worker: w.workerId, model: w.creation.model});
        const before = [w.session, w.turns];
        await awaitEvent({kinds: ["operator.continue"]});
        const saved = w.session;
        const fresh = await send(w, "fresh");
        await close(w);
        await awaitEvent({kinds: ["operator.finish"]});
        let refused;
        try { await agent("after close", {session: saved}); }
        catch (e) { refused = e.name; }
        return [first, before, fresh, w.turns, refused];
    "#;
    check_replay(
        "label",
        source,
        json!(["already paid", [null, 0], "new work", 2, "HeldWorkerError"]),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_continuation_replays_the_skill_selection_the_release_sent() {
    let source = r#"
        export const defaults = {skills: ["missing"]};
        const first = agentStart("first", {skills: []});
        const result = await first.result;
        let reason;
        try { await agent("again", {session: first.session}); }
        catch (error) { reason = error.message; }
        await awaitEvent({kinds: ["operator.continue"]});
        const outcome = [result, reason, await agent("fresh", {skills: []})];
        await awaitEvent({kinds: ["operator.finish"]});
        return outcome;
    "#;
    check_replay(
        "skills",
        source,
        json!([
            "already paid",
            "skills cannot be changed on a continued session; select them when creating the worker",
            "new work"
        ]),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caught_opening_refusal_keeps_its_place_before_the_wait() {
    let source = r#"
        let reason;
        try { await session({elements: ["owner"]}); }
        catch (error) { reason = error.message; }
        await awaitEvent({kinds: ["operator.continue"]});
        const outcome = [reason, await agent("fresh")];
        await awaitEvent({kinds: ["operator.finish"]});
        return outcome;
    "#;
    check_replay(
        "opening",
        source,
        json!(["unknown session() option 'elements'", "new work"]),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caught_turn_refusal_leaves_the_worker_available_after_the_wait() {
    let source = r#"
        export const defaults = {variables: {owner: "Ada"}};
        const w = await session();
        let reason;
        try { await send(w, "first"); }
        catch (error) { reason = error.message; }
        await awaitEvent({kinds: ["operator.continue"]});
        const outcome = [reason, await send(w, "fresh")];
        await awaitEvent({kinds: ["operator.finish"]});
        return outcome;
    "#;
    let reason = "HeldWorkerError: worker 3e9adf73-4417-4285-88a8-19c62c539d22 \
                  cannot change fallback model or context composition after creation";
    check_replay("turn", source, json!([reason, "new work"])).await;
}
