//! A surface's notes and the library changed by an agent, as the surface
//! panel and the library do it.

use serde_json::{Value, json};
use swage_tool::session_policy::CallEffect;

use super::super::tests::{context, resource_tool, sqlite_state_with_session};

#[test]
fn reading_observes_and_every_change_acts() {
    let tool = resource_tool("surface");
    for operation in [
        "list_surfaces",
        "get_surface",
        "list_library",
        "get_library_entry",
    ] {
        assert_eq!(
            tool.effect(&json!({"operation": operation})),
            CallEffect::Observe,
            "{operation}"
        );
    }
    for operation in [
        "update_surface_annotation",
        "delete_surface_annotation",
        "update_library_entry",
        "delete_library_entry",
    ] {
        assert_eq!(
            tool.effect(&json!({"operation": operation})),
            CallEffect::Act,
            "{operation}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_edits_and_deletes_a_note_and_retags_and_deletes_a_library_entry() {
    let (state, session_id) = sqlite_state_with_session().await;
    let tool = resource_tool("surface");
    let context = context(&state, session_id);
    let call = |call: Value| {
        let tool = tool.clone();
        let context = context.clone();
        async move { tool.execute(call, &context).await }
    };

    let surface = call(json!({
        "operation": "create_surface",
        "path": {"session_id": session_id},
        "body": {"title": "Plan"},
    }))
    .await
    .expect("a surface is created");
    let surface_id = surface["id"].as_str().expect("an id").to_owned();
    let written = call(json!({
        "operation": "write_surface_module",
        "path": {"surface_id": surface_id},
        "body": {"kind": "document", "source": "# Plan"},
    }))
    .await
    .expect("a module is written");
    let module_id = written["module"]["id"]
        .as_str()
        .expect("a module")
        .to_owned();

    let noted = call(json!({
        "operation": "create_surface_annotation",
        "path": {"surface_id": surface_id},
        "body": {"module_id": module_id, "body": "Check the dates"},
    }))
    .await
    .expect("a note is left");
    let note = &noted;
    let note_id = note["id"].as_str().expect("a note id").to_owned();
    assert_eq!(note["author"], "gateway", "the note is the agent's: {note}");

    let edited = call(json!({
        "operation": "update_surface_annotation",
        "path": {"annotation_id": note_id},
        "body": {"body": "Dates checked", "tags": ["done"]},
    }))
    .await
    .expect("the note is edited");
    assert_eq!(edited["body"], "Dates checked", "{edited}");
    assert_eq!(edited["author"], "gateway", "{edited}");

    call(json!({
        "operation": "delete_surface_annotation",
        "path": {"annotation_id": note_id},
    }))
    .await
    .expect("the note is deleted");
    let read = call(json!({"operation": "get_surface", "path": {"surface_id": surface_id}}))
        .await
        .expect("the surface reads");
    assert_eq!(read["modules"][0]["annotations"], json!([]), "{read}");

    let saved = call(json!({
        "operation": "save_surface_to_library",
        "path": {"surface_id": surface_id},
        "body": {"name": "Plan", "description": "A plan to work from."},
    }))
    .await
    .expect("the surface is saved");
    let entry_id = saved["id"].as_str().expect("an entry id").to_owned();
    let retagged = call(json!({
        "operation": "update_library_entry",
        "path": {"entry_id": entry_id},
        "body": {"tags": ["Planning"]},
    }))
    .await
    .expect("the entry is retagged");
    assert_eq!(retagged["tags"], json!(["planning"]), "{retagged}");
    assert_eq!(retagged["name"], "Plan", "{retagged}");
    let library = call(json!({"operation": "list_library"}))
        .await
        .expect("the library reads");
    assert_eq!(
        library["entries"].as_array().map(Vec::len),
        Some(1),
        "retagging makes no second entry: {library}"
    );
    call(json!({
        "operation": "delete_library_entry",
        "path": {"entry_id": entry_id},
    }))
    .await
    .expect("the entry is deleted");
    let library = call(json!({"operation": "list_library"}))
        .await
        .expect("the library reads");
    assert_eq!(library["entries"], json!([]), "{library}");
}
