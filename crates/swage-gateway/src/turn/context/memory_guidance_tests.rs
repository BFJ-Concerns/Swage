use std::sync::Arc;

use swage_core::{CompletionRequest, Role};
use tokio::sync::{Mutex, mpsc};

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::make_state_offering_memory_read;
use crate::turn::process_turn;

/// All system text of the one captured provider request, and whether it
/// offered `memory_read`, so guidance in any system message is checked
/// against the tools the model was actually given.
fn memory_text_and_offer_of(
    captured: &Arc<std::sync::Mutex<Option<CompletionRequest>>>,
) -> (String, bool) {
    let request = captured
        .lock()
        .unwrap()
        .take()
        .expect("the provider saw one request");
    let offered = request
        .tool_definitions
        .iter()
        .any(|definition| definition["name"] == crate::tool::memory::MEMORY_READ_TOOL);
    let memory = request
        .messages
        .iter()
        .filter(|message| message.role() == Role::System)
        .map(ChatMessage::text_content)
        .collect::<Vec<_>>()
        .join("\n\n");
    assert!(memory.contains("## Memory index"), "{memory}");
    (memory, offered)
}

/// A scheduled turn reaches the same context assembly as a direct turn,
/// with real entries indexed from the session's retained configuration root.
async fn scheduled_memory_request(with_read_tool: bool) -> (String, bool) {
    let allow = if with_read_tool {
        vec![
            "file_read",
            "file_list",
            "file_write",
            "file_edit",
            "memory_read",
        ]
    } else {
        vec!["file_read", "file_list", "file_write", "file_edit"]
    };
    let (state, session_id, captured) = make_state_offering_memory_read(
        &allow,
        &[],
        None,
        Some(swage_storage::SessionOrigin::ScheduleRun {
            schedule_id: Uuid::new_v4(),
        }),
    )
    .await;
    crate::memory::write_entry(
        &state.config_root,
        &ScopeLocation::General,
        &crate::memory::MemoryReference::parse("general/planning").unwrap(),
        "The operator plans the following week on Friday.",
        "Private entry detail beyond the summary.",
    )
    .await
    .expect("populate the on-disk memory index");
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Review my weekly planning preference.".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("scheduled turn should complete");
    {
        let request = captured.lock().unwrap();
        let request = request.as_ref().expect("provider received the turn");
        let mut offered = request
            .tool_definitions
            .iter()
            .map(|definition| definition["name"].as_str().expect("named tool"))
            .collect::<Vec<_>>();
        offered.sort_unstable();
        let mut expected = allow;
        expected.sort_unstable();
        assert_eq!(offered, expected, "the scheduled request's exact tool list");
    }
    let (system, offered) = memory_text_and_offer_of(&captured);
    assert!(
        system.contains("general/planning — The operator plans the following week on Friday."),
        "real index summary: {system}"
    );
    assert!(
        !system.contains("Private entry detail beyond the summary."),
        "entry bodies require a read: {system}"
    );
    println!(
        "scheduled memory controls: populated summary present; body absent; exact tool list matches; memory_read offered={offered}"
    );
    (system, offered)
}

#[tokio::test]
async fn memory_scheduled_file_only_receives_summaries_as_all_readable_memory() {
    let (system, offered) = scheduled_memory_request(false).await;
    assert!(!offered);
    assert!(
        !system.contains("memory_read"),
        "no system message may direct an unavailable memory read: {system}"
    );
    assert!(
        system.contains(swage_context::memory::INDEX_ONLY),
        "summary-only guidance: {system}"
    );
}

#[tokio::test]
async fn memory_scheduled_with_read_tool_receives_entry_read_guidance() {
    let (system, offered) = scheduled_memory_request(true).await;
    assert!(offered);
    assert!(
        system.contains(swage_context::memory::READ_ROUTE),
        "entry-read guidance: {system}"
    );
}

/// The memory text names `memory_read` only in a session whose tools offer
/// it: a file-only agent is told the index is all it can read, while a
/// session with the tool is told to read an entry by its reference.
#[tokio::test]
async fn memory_guidance_names_the_read_tool_only_when_the_session_has_it() {
    for (allow, deny, offered) in [
        (&["file_read"][..], &[][..], false),
        (&["*"][..], &["memory_read"][..], false),
        (&["*"][..], &[][..], true),
    ] {
        let (state, session_id, captured) =
            make_state_offering_memory_read(allow, deny, None, None).await;
        let (tx, _rx) = mpsc::unbounded_channel();
        process_turn(
            &state,
            session_id,
            None,
            "Hello".to_string(),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .expect("turn should complete");

        let (memory, offered_to_model) = memory_text_and_offer_of(&captured);
        assert_eq!(
            offered_to_model, offered,
            "allow {allow:?} deny {deny:?}: the request's tool list"
        );
        assert_eq!(
            memory.contains("`memory_read`"),
            offered_to_model,
            "allow {allow:?} deny {deny:?}: {memory}"
        );
        if !offered {
            assert!(
                memory.contains("the summaries are all of memory you can read"),
                "a session without the tool is told what it can read: {memory}"
            );
        }
    }
}

/// A session hosted on a remote device is offered only the tools the device
/// advertises, so a granted `memory_read` the device does not carry is
/// withheld from the text as the dispatcher withholds it from the model.
#[tokio::test]
async fn memory_guidance_follows_the_device_hosts_advertised_tools() {
    let (state, session_id, captured) = make_state_offering_memory_read(
        &["*"],
        &[],
        Some(serde_json::json!({ "device_id": "bench" })),
        None,
    )
    .await;
    state.devices.lock().await.devices.insert(
        "bench".into(),
        crate::device::RegisteredDevice {
            device_id: "bench".into(),
            label: None,
            kind: crate::device::DeviceKind::AttachedDevice,
            shared_token_secret_ref: Some("secret://bench".into()),
            workspace_root: std::path::PathBuf::from("/"),
            workspace_roots: vec![std::path::PathBuf::from("/")],
            capabilities: vec!["shell".into(), "file_read".into()],
            registered_at: chrono::Utc::now(),
        },
    );
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Hello".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let (memory, offered_to_model) = memory_text_and_offer_of(&captured);
    assert!(
        !offered_to_model,
        "the device host withholds memory_read from the request's tool list"
    );
    assert!(
        !memory.contains("`memory_read`"),
        "a tool the device does not advertise is not named: {memory}"
    );
    assert!(memory.contains("the summaries are all of memory you can read"));
}

/// The tools that change one entry are offered in a conversation a person
/// opened, under the ordinary wildcard grant, and the memory text names
/// them there; a delegated child, a scheduled run and a workflow worker
/// granted the same are offered none of them and are told they do not
/// write memory.
#[tokio::test]
async fn only_a_person_s_conversation_is_offered_the_tools_that_change_memory() {
    use crate::tool::memory::{MEMORY_DELETE_TOOL, MEMORY_EDIT_TOOL, MEMORY_SAVE_TOOL};
    let changing = [MEMORY_SAVE_TOOL, MEMORY_EDIT_TOOL, MEMORY_DELETE_TOOL];
    for (origin, person) in [
        (swage_storage::SessionOrigin::Direct, true),
        (
            swage_storage::SessionOrigin::Delegation {
                parent_session_id: uuid::Uuid::new_v4(),
            },
            false,
        ),
        (
            swage_storage::SessionOrigin::ScheduleRun {
                schedule_id: uuid::Uuid::new_v4(),
            },
            false,
        ),
    ] {
        let label = origin.kind();
        let (state, session_id, captured) =
            make_state_offering_memory_read(&["*"], &[], None, Some(origin)).await;
        let (tx, _rx) = mpsc::unbounded_channel();
        process_turn(
            &state,
            session_id,
            None,
            "Hello".to_string(),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .expect("turn should complete");

        let request = captured
            .lock()
            .unwrap()
            .clone()
            .expect("the provider saw one request");
        for name in changing {
            assert_eq!(
                request
                    .tool_definitions
                    .iter()
                    .any(|definition| definition["name"] == name),
                person,
                "{label}: {name} in the request's tool list"
            );
        }
        let (memory, _) = memory_text_and_offer_of(&captured);
        for name in changing {
            assert_eq!(
                memory.contains(&format!("`{name}`")),
                person,
                "{label}: {name} named in the memory text: {memory}"
            );
        }
    }
}
