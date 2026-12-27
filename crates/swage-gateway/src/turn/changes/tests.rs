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
    turn_changes(&state, turn_id, &[]).await.unwrap()
}

#[test]
fn only_the_parts_that_differ_are_shown() {
    let before = json!({ "model": "m", "messages": ["a", "b", "c"], "is_error": false });
    let after = json!({ "model": "m", "messages": ["a", "B", "new", "c"] });
    assert_eq!(
        what_changed(&before, &after),
        Some((
            json!({ "messages": ["b"] }),
            json!({ "messages": ["B", "new"] })
        ))
    );
    assert_eq!(
        what_changed(&json!({ "x": 1, "y": null }), &json!({ "x": 1 })),
        None
    );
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
    let step = |position: &str, serves: &str, turn: Uuid, result: Value| {
        event(
            "turn_graph_step",
            "tidy",
            json!({
                "turn_id": turn, "site": "tool_dispatch", "outcome": "completed",
                "step": {
                    "id": "tidy", "slot": "tool_dispatch", "position": position,
                    "filler": { "kind": "plugin", "name": "house" },
                },
                "implementation": serves,
                "input": { "call_id": "c1", "content": "raw", "is_error": false },
                "result": result,
            }),
        )
    };
    let tidied = json!({ "call_id": "c1", "content": "tidied" });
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
            step("after", "plugin house", turn_id, tidied.clone()),
            step("after", "plugin house-two", turn_id, tidied.clone()),
            // Handed back as it was, and another turn's.
            step(
                "after",
                "plugin house",
                turn_id,
                json!({ "call_id": "c1", "content": "raw" }),
            ),
            step("after", "plugin house", Uuid::new_v4(), tidied),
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
