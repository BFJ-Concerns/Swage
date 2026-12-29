use std::sync::Arc;

use serde_json::json;
use swage_storage::{NewAuditEvent, SqliteStorage, Storage, TopicStore};

use super::*;

fn event(kind: &str, plugin: &str, metadata: Value) -> NewAuditEvent {
    NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        session_id: None,
        entity_kind: "plugin".into(),
        entity_id: plugin.into(),
        event_kind: kind.into(),
        summary: String::new(),
        metadata,
    }
}

async fn changes_of(turn_id: Uuid, events: Vec<NewAuditEvent>) -> Vec<TurnChange> {
    changes_while(turn_id, events, false).await
}

async fn changes_while(
    turn_id: Uuid,
    events: Vec<NewAuditEvent>,
    running: bool,
) -> Vec<TurnChange> {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let root = tempfile::tempdir().unwrap();
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    for event in events {
        state.storage.create_audit_event(event).await.unwrap();
    }
    // Hooks and steps can share a clock tick. They must still appear in
    // the order in which they passed their values on.
    storage
        .with_conn(|conn| {
            conn.execute(
                "UPDATE audit_events SET created_at = '2026-01-01T00:00:00Z'",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    turn_changes(&state, turn_id, &[], running).await.unwrap()
}

#[test]
fn only_the_parts_that_differ_are_shown() {
    let before = json!({ "model": "m", "messages": ["a", "b", "c"] });
    let after = json!({ "model": "m", "messages": ["a", "B", "new", "c"] });
    assert_eq!(
        what_changed(&before, &after),
        Some((
            json!({ "messages": ["b"] }),
            json!({ "messages": ["B", "new"] })
        ))
    );
    // A script hands a whole number back without its fraction.
    assert_eq!(
        what_changed(&json!({ "x": [1.0, 2] }), &json!({ "x": [1, 2] })),
        None
    );
    assert!(
        what_changed(
            &json!(9_007_199_254_740_993_u64),
            &json!(9_007_199_254_740_992_u64)
        )
        .is_some()
    );
}

#[test]
fn an_empty_or_false_value_added_or_taken_away_is_a_change() {
    for value in [json!(false), json!(null), json!(""), json!([]), json!({})] {
        let without = json!({ "arguments": { "ref": "e1" } });
        let with = json!({ "arguments": { "ref": "e1", "replace": value } });
        let part = json!({ "arguments": { "replace": value } });
        let none = json!({ "arguments": {} });
        assert_eq!(
            what_changed(&without, &with),
            Some((none.clone(), part.clone()))
        );
        assert_eq!(what_changed(&with, &without), Some((part, none)));
    }
}

#[test]
fn a_long_string_is_cut_and_says_so() {
    let mut value = json!(["é".repeat(MAX_SHOWN_CHARS + 3)]);
    shorten(&mut value);
    let text = value[0].as_str().unwrap();
    assert!(text.ends_with("é… (3 more characters, kept in the audit log)"));
}

#[tokio::test(flavor = "multi_thread")]
async fn each_change_names_what_made_it_and_another_turns_are_left_out() {
    let turn_id = Uuid::new_v4();
    let step = |position: &str, location: Value, turn: Uuid, result: Value| {
        event(
            "turn_graph_step",
            "tidy",
            json!({
                "turn_id": turn, "site": "tool_dispatch", "outcome": "completed",
                "step": {
                    "id": "tidy", "slot": "tool_dispatch", "position": position,
                    "filler": { "kind": "plugin", "name": "house" },
                },
                "implementation": "plugin house", "location": location,
                "input": { "call_id": "c1", "content": "raw", "is_error": false },
                "result": result,
            }),
        )
    };
    let tidied = json!({ "call_id": "c1", "content": "tidied", "is_error": false });
    let changes = changes_of(
        turn_id,
        vec![
            event(
                "tool_call_rewritten",
                "guard",
                json!({
                    "turn_id": turn_id, "call_id": "c1", "location": "tool_call",
                    "from": { "name": "shell", "arguments": { "command": "ls", "cwd": "/" } },
                    "to": { "name": "shell", "arguments": { "command": "ls -a", "cwd": "/" } },
                }),
            ),
            event(
                InboundRewrite::EVENT_KIND,
                "tidier",
                json!({
                    "turn_id": turn_id, "location": "hooks.message_inbound.tidy",
                    "from": " hi", "to": "hi",
                }),
            ),
            step("after", Value::Null, turn_id, tidied.clone()),
            // Drawn where another could have been, the named plugin or not.
            step("after", json!("slot.tidy"), turn_id, tidied.clone()),
            // Handed back as it was, and another turn's.
            step(
                "after",
                Value::Null,
                turn_id,
                json!({ "call_id": "c1", "content": "raw", "is_error": false }),
            ),
            step("after", Value::Null, Uuid::new_v4(), tidied),
        ],
    )
    .await;

    let shown: Vec<_> = changes
        .iter()
        .map(|change| (&change.by, change.changed, &change.before, &change.after))
        .collect();
    let house = TurnChangeMaker::Plugin {
        name: "house".into(),
    };
    let guard = TurnChangeMaker::Plugin {
        name: "guard".into(),
    };
    let variant = TurnChangeMaker::Location {
        location: "slot.tidy".into(),
    };
    let tidy = TurnChangeMaker::Location {
        location: "hooks.message_inbound.tidy".into(),
    };
    let (raw, clean) = (json!({ "content": "raw" }), json!({ "content": "tidied" }));
    assert_eq!(
        shown,
        [
            (
                &guard,
                Part::ToolCall,
                &json!({ "arguments": { "command": "ls" } }),
                &json!({ "arguments": { "command": "ls -a" } }),
            ),
            (&tidy, Part::Message, &json!(" hi"), &json!("hi")),
            (&house, Part::ToolResult, &raw, &clean),
            (&variant, Part::ToolResult, &raw, &clean),
        ]
    );
    assert!(
        changes
            .iter()
            .all(|c| c.changed == Part::Message || c.call_id.as_deref() == Some("c1"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_step_around_the_curator_changes_its_message_and_its_reply() {
    let turn_id = Uuid::new_v4();
    let step = |position: &str, input: Value, result: Value| {
        event(
            "turn_graph_step",
            "frame",
            json!({
                "turn_id": turn_id, "site": "curator", "outcome": "completed",
                "step": {
                    "id": "frame", "slot": "curator", "position": position,
                    "filler": { "kind": "plugin", "name": "house" },
                },
                "implementation": "plugin house", "input": input, "result": result,
            }),
        )
    };
    let changes = changes_of(
        turn_id,
        vec![
            step(
                "before",
                json!({ "brief": "Read." }),
                json!({ "brief": "Read closely." }),
            ),
            step(
                "after",
                json!({ "reply": "Done." }),
                json!({ "reply": "Done, signed." }),
            ),
        ],
    )
    .await;
    let shown: Vec<_> = changes
        .iter()
        .map(|change| (change.changed, &change.after))
        .collect();
    assert_eq!(
        shown,
        [
            (Part::Message, &json!({ "brief": "Read closely." })),
            (Part::Reply, &json!({ "reply": "Done, signed." })),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_streamed_replys_rewrites_are_one_change_for_each_call() {
    let turn_id = Uuid::new_v4();
    let piece = |call: &str, handed: &str, passed: &str| {
        event(
            REPLY_REWRITTEN_EVENT,
            "polite",
            json!({
                "turn_id": turn_id, "call_id": call, "wrapper": "soften", "location": null,
                "parts": [{
                    "part": "body", "handed": { "text": handed }, "passed": { "text": passed },
                }],
            }),
        )
    };
    let changes = changes_of(
        turn_id,
        vec![
            piece("one", "No", "Per"),
            piece("two", "x", "y"),
            piece("one", ".", "haps."),
        ],
    )
    .await;

    let shown: Vec<_> = changes
        .iter()
        .map(|change| (change.changed, change.before.clone(), change.after.clone()))
        .collect();
    assert_eq!(
        shown,
        [
            (Part::Reply, json!("No."), json!("Perhaps.")),
            (Part::Reply, json!("x"), json!("y")),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_handed_back_as_it_came_is_no_change() {
    let turn_id = Uuid::new_v4();
    let reply = |parts: Value| {
        event(
            REPLY_REWRITTEN_EVENT,
            "holds",
            json!({
                "turn_id": turn_id, "call_id": "one", "wrapper": "holds", "location": null,
                "parts": parts,
            }),
        )
    };
    // Held until the end, and split where the transport split a character.
    let held = || {
        vec![
            reply(json!([{
                "part": "body", "handed": { "base64": "Y2Fmww==" }, "passed": { "text": "" },
            }])),
            reply(json!([{
                "part": "body", "handed": { "base64": "qSE=" }, "passed": { "text": "" },
            }])),
        ]
    };
    let mut whole = held();
    whole.push(reply(
        json!([{ "part": "end", "passed": { "text": "café!" } }]),
    ));
    assert_eq!(changes_of(turn_id, whole).await, []);

    // Held, the reply is no change while more of it may come, and one once
    // the turn has ended without it.
    assert_eq!(changes_while(turn_id, held(), true).await, []);
    let dropped = changes_of(turn_id, held()).await;
    assert_eq!(dropped.len(), 1);
    assert_eq!(
        (&dropped[0].before, &dropped[0].after),
        (&json!("café!"), &json!(""))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_summary_request_handed_back_as_it_came_is_no_change() {
    let turn_id = Uuid::new_v4();
    // The step is given the catalogue's name for the model; the request it
    // leaves names the provider's.
    let step = |said: &str| {
        event(
            "turn_graph_step",
            "prepare",
            json!({
                "turn_id": turn_id, "site": "succession", "outcome": "completed",
                "step": {
                    "id": "prepare", "slot": "succession", "position": "before",
                    "filler": { "kind": "plugin", "name": "house" },
                },
                "implementation": "plugin house", "location": null,
                "input": { "messages": [{ "role": "user", "content": "raw" }], "model": "chosen" },
                "result": {
                    "messages": [{ "role": "user", "content": said }], "model": "upstream-id",
                },
            }),
        )
    };
    let changes = changes_of(turn_id, vec![step("raw"), step("prepared")]).await;
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(changes[0].changed, Part::SummaryRequest);
    assert_eq!(
        changes[0].after,
        json!({ "messages": [{ "role": "user", "content": "prepared" }] })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_step_that_leaves_out_what_is_not_read_from_it_changed_nothing() {
    let turn_id = Uuid::new_v4();
    let message = |text: &str| {
        json!({
            "id": "00000000-0000-0000-0000-000000000001", "role": "user",
            "content": [{ "type": "text", "text": text }],
            "created_at": "2026-01-01T00:00:00Z",
        })
    };
    let step = |site: &str, input: Value, result: Value| {
        event(
            "turn_graph_step",
            "look",
            json!({
                "turn_id": turn_id, "site": site, "outcome": "completed",
                "step": {
                    "id": "look", "slot": site, "position": "before",
                    "filler": { "kind": "plugin", "name": "house" },
                },
                "implementation": "plugin house", "location": null,
                "input": input, "result": result,
            }),
        )
    };
    let given = json!({
        "elements": [{
            "name": "history", "priority": 10,
            "messages": [message("hi")], "rendered_messages": [message("hi")],
            "report": { "name": "history", "source": "history", "priority": 10, "token_count": 1 },
        }],
        "variables": {}, "assembly_name": "default", "budget": null,
    });
    let returned = |priority: i32, said: &str| {
        json!({
            "elements": [{
                "name": "history", "priority": priority, "rendered_messages": [message(said)],
            }],
            "variables": {}, "assembly_name": "default",
        })
    };
    // An optional field written out as empty is read as one left out.
    let mut spelled = message("hi");
    spelled["name"] = Value::Null;
    spelled["delivered"] = json!(false);
    let changes = changes_of(
        turn_id,
        vec![
            step("context_program", given.clone(), returned(10, "hi")),
            step(
                "model_call",
                json!({ "messages": [message("hi")] }),
                json!({ "messages": [spelled] }),
            ),
            step("context_program", given.clone(), returned(20, "hi")),
            step("context_program", given, returned(10, "hello")),
        ],
    )
    .await;
    assert_eq!(changes.len(), 2, "{changes:?}");
    assert_eq!(changes[0].after["elements"][0]["priority"], 20);
    let said = &changes[1].after["elements"][0]["rendered_messages"][0]["content"][0]["text"];
    assert_eq!(said, "hello");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_final_comparison_falls_back_to_the_parts_in_reply_order() {
    let turn = Uuid::new_v4();
    let parts = || {
        vec![
            event(
                REPLY_REWRITTEN_EVENT,
                "outer",
                json!({
                    "turn_id":turn, "call_id":"one", "wrapper":"outer", "reply_order":1,
                    "parts":[{"handed":{"text":"a"}, "passed":{"text":"A"}}]
                }),
            ),
            event(
                REPLY_REWRITTEN_EVENT,
                "another",
                json!({
                    "turn_id":turn, "call_id":"two", "wrapper":"another", "reply_order":0,
                    "parts":[{"handed":{"text":"x"}, "passed":{"text":"X"}}]
                }),
            ),
            event(
                REPLY_REWRITTEN_EVENT,
                "drawn",
                json!({
                    "turn_id":turn, "call_id":"one", "wrapper":"inner", "reply_order":0,
                    "location":"wrapper.clean",
                    "parts":[{"handed":{"text":"b"}, "passed":{"base64":"Qg=="}}]
                }),
            ),
        ]
    };
    assert!(changes_while(turn, parts(), true).await.is_empty());
    let changes = changes_of(turn, parts()).await;
    assert_eq!(
        changes
            .iter()
            .map(|change| &change.after)
            .collect::<Vec<_>>(),
        [&json!("B"), &json!("A"), &json!("X")]
    );
    assert_eq!(
        changes[0].by,
        TurnChangeMaker::Location {
            location: "wrapper.clean".into()
        }
    );
    assert!(!serde_json::to_string(&changes).unwrap().contains("drawn"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_requeued_request_shows_only_the_rewrites_of_its_current_admission() {
    use swage_storage::model::NewQueuedTurnInput;
    let (_root, state, session_id, thread_id) = conversation().await;
    let db = &state.storage;
    let request = db
        .enqueue_turn_input(NewQueuedTurnInput {
            limits_handed_on: None,
            own_turn: true,
            requested_model: None,
            turn_options: None,
            skill_names: vec![],
            delivery_targets: vec![],
            attended: false,
            client_id: None,
            session_id,
            thread_id,
            origin: swage_storage::MessageOrigin::User,
            content: "input".into(),
            attachments: vec![],
            schedule_run_id: None,
            channel_message_ids: vec![],
        })
        .await
        .unwrap();
    for to in ["cancelled", "current"] {
        let batch = db
            .drain_queued_turn_inputs(session_id, "gateway")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(batch.turn.id, request.id);
        db.create_audit_event(
            InboundRewrite {
                plugin: "tidy".into(),
                location: "message_inbound".into(),
                from: "input".into(),
                to: to.into(),
            }
            .into_audit_event(session_id, request.id),
        )
        .await
        .unwrap();
        if to == "cancelled" {
            db.restore_unadmitted_queue(request.id)
                .await
                .unwrap()
                .unwrap();
        }
    }
    let shown = turn_changes(&state, request.id, &[], true).await.unwrap();
    assert_eq!(
        shown.iter().map(|change| &change.after).collect::<Vec<_>>(),
        [&json!("current")]
    );
}

async fn conversation() -> (tempfile::TempDir, AppState, Uuid, Uuid) {
    use swage_storage::model::NewThread;
    use swage_storage::store::ThreadStore;
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    let db = &state.storage;
    let topic = storage.general_scope().await.unwrap();
    let session = db
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let thread = ThreadStore::create(
        &**db,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id,
        },
    )
    .await
    .unwrap();
    (root, state, session.id, thread.id)
}

#[tokio::test(flavor = "multi_thread")]
async fn nested_changes_follow_the_outer_round_even_when_the_parent_id_repeats() {
    use swage_storage::model::{NewToolCall, NewTurn, TurnState};
    let (_root, state, _, thread_id) = conversation().await;
    let db = &state.storage;
    let turn = db
        .create_turn(NewTurn {
            thread_id,
            agent_id: "gateway".into(),
            state: TurnState::Processing,
            user_input: Some("work".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let call = |id: &str, tool: &str, parent: Option<&str>, provider_round, position| NewToolCall {
        turn_id: turn.id,
        agent_id: "gateway".into(),
        call_id: id.into(),
        tool: tool.into(),
        arguments: "{}".into(),
        result: None,
        model_result: None,
        execution: None,
        status: None,
        duration_ms: None,
        truncated: false,
        total_bytes: None,
        provider_round,
        position,
        parent_call_id: parent.map(str::to_owned),
        display_summary: None,
    };
    for round in [1, 2] {
        db.create_tool_call(call("python", "python_execute", None, round, round))
            .await
            .unwrap();
        let child = format!("child-{round}");
        let nested = db
            .create_tool_call(call(&child, "read", Some("python"), 0, 0))
            .await
            .unwrap();
        for (position, field) in [("before", "arguments"), ("after", "content")] {
            db.create_audit_event(event(
                "turn_graph_step",
                "edit",
                json!({
                    "turn_id": turn.id, "site":"tool_dispatch", "outcome":"completed",
                    "step":{"id":"edit","slot":"tool_dispatch","position":position,
                        "filler":{"kind":"plugin","name":"house"}},
                    "tool_call_record_id":nested.id,
                    "input":{"call_id":child,(field):"original"},
                    "result":{"call_id":child,(field):"changed"}
                }),
            ))
            .await
            .unwrap();
        }
        let refused = db
            .create_tool_call(call(&format!("inner-{round}"), "write", Some(&child), 0, 0))
            .await
            .unwrap();
        db.create_audit_event(event(
            "tool_call_refused",
            "guard",
            json!({
                "turn_id":turn.id,"call_id":refused.call_id,"tool_call_record_id":refused.id,
                "name":"write","reason":"unavailable","location":"tool_call"
            }),
        ))
        .await
        .unwrap();
    }
    let changes = turn_changes(&state, turn.id, &[], true).await.unwrap();
    assert_eq!(
        changes
            .iter()
            .map(|c| (c.tool.as_deref(), c.round, c.changed))
            .collect::<Vec<_>>(),
        [1, 2]
            .into_iter()
            .flat_map(|round| [
                (Some("read"), Some(round), Part::ToolCall),
                (Some("read"), Some(round), Part::ToolResult),
                (Some("write"), Some(round), Part::ToolRefusal),
            ])
            .collect::<Vec<_>>()
    );
}
