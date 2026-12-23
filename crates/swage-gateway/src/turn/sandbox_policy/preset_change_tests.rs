use std::time::Duration;

use serde_json::{Value, json};
use swage_core::StreamChunk;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewThread, NewTopic, TopicSlug, TurnState};
use swage_storage::store::{
    ApprovalStore, AuditStore, SessionStore, ThreadStore, ToolCallStore, TopicStore, TurnStore,
};
use tokio::sync::{Mutex, mpsc};

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{MultiRoundMockProvider, SwageHomeGuard};
use crate::turn::process_turn;

#[tokio::test(flavor = "multi_thread")]
async fn configuration_bundle_switches_the_preset_and_refuses_further_calls_under_the_old_one() {
    let home = SwageHomeGuard::new();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let general = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(new_session(general.id))
        .await
        .unwrap();
    let thread = ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let topic = TopicStore::create(
        storage.as_ref(),
        NewTopic {
            name: "Research".into(),
            slug: TopicSlug::new("research").unwrap(),
        },
    )
    .await
    .unwrap();
    TopicStore::update(
        storage.as_ref(),
        topic.id,
        None,
        Some("Initial description".into()),
        None,
        None,
    )
    .await
    .unwrap();
    let reads = [
        (
            "model_provider",
            json!({"action": "list"}),
            json!({"action": "list", "provider": "", "model": "List", "make_default": false}),
        ),
        (
            "security_settings",
            json!({"action": "read", "scope": "topic", "topic_id": topic.id}),
            json!({
                "action": "read", "scope": "topic", "topic_id": topic.id,
                "sandbox_enabled": null, "sandbox_network": "",
                "require_approval": [], "access_gate": "", "permission_preset": ""
            }),
        ),
    ];
    let mut tool_round = Vec::new();
    for (tool, canonical, padded) in &reads {
        for (shape, arguments) in [("canonical", canonical), ("padded", padded)] {
            tool_round.push(StreamChunk::ToolUse {
                call_id: format!("{tool}-{shape}"),
                name: (*tool).into(),
                arguments: arguments.clone(),
            });
        }
    }
    tool_round.extend([
        StreamChunk::ToolUse {
            call_id: "model_provider-all-empty".into(),
            name: "model_provider".into(),
            arguments: json!({"action": "list", "provider": "", "model": "", "default_effort": ""}),
        },
        StreamChunk::ToolUse {
            call_id: "model_provider-unknown".into(),
            name: "model_provider".into(),
            arguments: json!({"action": "list", "model": "", "unknown": ""}),
        },
        StreamChunk::ToolUse {
            call_id: "security-empty-topic".into(),
            name: "security_settings".into(),
            arguments: json!({"action": "read", "scope": "topic", "topic_id": "", "sandbox_network": ""}),
        },
        StreamChunk::ToolUse {
            call_id: "security-empty-topic-at-install".into(),
            name: "security_settings".into(),
            arguments: json!({
                "action": "read", "scope": "install", "topic_id": "",
                "sandbox_enabled": null, "sandbox_network": "",
                "require_approval": [], "access_gate": "", "permission_preset": ""
            }),
        },
        StreamChunk::ToolUse {
            call_id: "topic-update".into(),
            name: "topic".into(),
            arguments: json!({
                "operation": "update_topic",
                "path": {"id": topic.id},
                "body": {"description": "Updated description"},
            }),
        },
        StreamChunk::ToolUse {
            call_id: "security-update".into(),
            name: "security_settings".into(),
            arguments: json!({"action": "save", "scope": "topic", "topic_id": topic.id, "sandbox_enabled": false}),
        },
        StreamChunk::ToolUse {
            call_id: "read-session".into(),
            name: "security_settings".into(),
            arguments: json!({"action": "read", "scope": "session"}),
        },
        StreamChunk::ToolUse {
            call_id: "same-preset".into(),
            name: "security_settings".into(),
            arguments: json!({"action": "save", "scope": "session", "permission_preset": "workspace"}),
        },
        StreamChunk::ToolUse {
            call_id: "loosen".into(),
            name: "security_settings".into(),
            arguments: json!({"action": "save", "scope": "session", "permission_preset": "unrestricted"}),
        },
        StreamChunk::ToolUse {
            call_id: "repeat-loosening".into(),
            name: "security_settings".into(),
            arguments: json!({"action": "save", "scope": "session", "permission_preset": "unrestricted"}),
        },
        StreamChunk::ToolUse {
            call_id: "switch".into(),
            name: "security_settings".into(),
            arguments: json!({"action": "save", "scope": "session", "permission_preset": "read_only"}),
        },
        StreamChunk::ToolUse {
            call_id: "later".into(),
            name: "agent_definition".into(),
            arguments: json!({"action": "list"}),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]);
    let provider = Arc::new(MultiRoundMockProvider::new(vec![
        tool_round,
        vec![
            StreamChunk::Delta {
                content: "Preset switched.".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]));
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.allow = vec!["configuration".into()];
    config.runtime.tools.permissions.require_approval =
        vec![swage_config::model::RequireApprovalEntry::Simple(
            "agent_definition".into(),
        )];
    let dispatcher =
        crate::startup::build_tool_dispatcher_with_browser(&config, storage.clone(), false);
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        provider,
        config,
        dispatcher,
        None,
        home.path().to_path_buf(),
    )
    .with_test_sandbox();

    let (tx, _rx) = mpsc::unbounded_channel();
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        process_turn(
            &state,
            session.id,
            None,
            "Switch this session to read-only.",
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        ),
    )
    .await;
    if result.is_err() {
        let pending = storage.list_all_pending().await.unwrap();
        let subjects: Vec<_> = pending.iter().map(|question| &question.subject).collect();
        panic!("configuration turn did not finish, pending questions: {subjects:?}");
    }
    result.unwrap().unwrap();

    let turn = storage
        .list_turns_by_thread(thread.id)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(turn.state, TurnState::Completed);
    let calls = storage.list_tool_calls_by_turn(turn.id).await.unwrap();
    let call = |id: &str| calls.iter().find(|call| call.call_id == id).unwrap();
    for (tool, canonical, padded) in reads {
        let clean = call(&format!("{tool}-canonical"));
        let filled = call(&format!("{tool}-padded"));
        assert_eq!(
            clean.status.as_deref(),
            Some("success"),
            "{tool}: {clean:?}"
        );
        assert_eq!(
            filled.status.as_deref(),
            Some("success"),
            "{tool}: {filled:?}"
        );
        assert_eq!(filled.result, clean.result, "{tool}");
        assert!(clean.admitted_as.is_none(), "{tool}");
        assert_eq!(
            serde_json::from_str::<Value>(&filled.arguments).unwrap(),
            padded
        );
        let admitted = filled.admitted_as.as_ref().expect("normalised invocation");
        assert_eq!(admitted.tool, tool);
        assert_eq!(admitted.arguments, canonical);
    }
    let all_empty = call("model_provider-all-empty");
    assert_eq!(all_empty.status.as_deref(), Some("success"));
    assert_eq!(all_empty.result, call("model_provider-canonical").result);
    assert_eq!(
        call("model_provider-unknown").status.as_deref(),
        Some("error")
    );
    for (id, guidance) in [
        (
            "security-empty-topic",
            "Omit topic_id to use the current session's topic, or use a topic ID from the topic list.",
        ),
        (
            "security-empty-topic-at-install",
            "Omit topic_id for install scope.",
        ),
    ] {
        let refused = call(id);
        assert_eq!(refused.status.as_deref(), Some("error"));
        assert!(refused.model_result.as_deref().unwrap().contains(guidance));
    }
    let reading: swage_core::CompactToolReplay =
        serde_json::from_str(call("read-session").model_result.as_deref().unwrap()).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&reading.preview).unwrap()["permission_preset"],
        "workspace"
    );
    for (id, status, previous_preset, preset) in [
        ("same-preset", "unchanged", "workspace", "workspace"),
        ("loosen", "changed", "workspace", "unrestricted"),
        (
            "repeat-loosening",
            "unchanged",
            "unrestricted",
            "unrestricted",
        ),
        ("switch", "changed", "unrestricted", "read_only"),
    ] {
        let result = call(id);
        assert_eq!(result.status.as_deref(), Some("success"));
        let replay: swage_core::CompactToolReplay =
            serde_json::from_str(result.model_result.as_deref().unwrap()).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&replay.preview).unwrap(),
            json!({"status": status, "previous_preset": previous_preset, "permission_preset": preset}),
        );
    }
    let refused = call("later");
    assert_eq!(
        serde_json::to_value(refused.execution).unwrap()["stage"],
        "not_started"
    );
    assert!(
        refused
            .result
            .as_deref()
            .unwrap()
            .contains("permission preset changed")
    );
    assert_eq!(
        storage
            .get_session(session.id)
            .await
            .unwrap()
            .unwrap()
            .permission_preset,
        Some(swage_protocol::client::permission::PermissionPreset::ReadOnly),
    );
    let changes = storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            entity_kind: Some("session_permission_preset".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(changes.len(), 2);
    for (prior, next) in [("workspace", "unrestricted"), ("unrestricted", "read_only")] {
        let change = changes
            .iter()
            .find(|change| change.metadata["prior_state"]["preset"] == prior)
            .unwrap();
        assert_eq!(change.session_id, Some(session.id));
        assert_eq!(change.metadata["source"], "security_settings");
        assert_eq!(change.metadata["new_state"]["preset"], next);
    }

    for (kind, setting, prior, new) in [
        (
            "topic",
            "description",
            serde_json::json!("Initial description"),
            serde_json::json!("Updated description"),
        ),
        (
            "security_settings",
            "sandbox_enabled",
            serde_json::Value::Null,
            serde_json::json!(false),
        ),
    ] {
        let changes = storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                entity_kind: Some(kind.into()),
                entity_id: Some(topic.id.to_string()),
                event_kind: Some("configuration_change".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(changes.len(), 1, "{kind}");
        let change = &changes[0];
        assert_eq!(change.session_id, Some(session.id));
        assert_eq!(change.metadata["source"], kind);
        for (side, expected) in [("prior_state", prior), ("new_state", new)] {
            let snapshot = &change.metadata[side];
            let fields = snapshot.get("overrides").unwrap_or(snapshot);
            assert_eq!(fields[setting], expected, "{kind} {side}");
        }
    }
}
