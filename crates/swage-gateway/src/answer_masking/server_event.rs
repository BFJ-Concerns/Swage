use swage_core::secret_masking::mask_record_text;
use swage_protocol::client::{
    question::QuestionSubject,
    resource::{Resource, ResourceItem},
    websocket::{SchemaValidationError, ServerEvent},
};
use swage_storage::store::SecretStore;

use super::{
    confirmed_keys, mask_admitted_call, mask_message, mask_optional_payload, mask_optional_text,
    mask_payload, mask_queued_message, workflow,
};

pub(crate) async fn server_event_text(
    store: &dyn SecretStore,
    event: ServerEvent,
) -> Result<String, serde_json::Error> {
    serde_json::to_string(&mask_server_event(store, event).await)
}

/// `event` as a conversation's views are sent it, registered secret values
/// masked. LiveTurn masks replies and reasoning across pieces before
/// sending them to the conversation and its replay buffer.
pub(crate) async fn mask_server_event(
    store: &dyn SecretStore,
    mut event: ServerEvent,
) -> ServerEvent {
    let secrets = store.registered_secret_values().current();
    if !secrets.is_empty() {
        mask_event_references(store, &mut event, &secrets).await;
        mask_event_content(&mut event, &secrets);
    }
    event
}

/// Provider and model strings can name records or carry supplied text
/// (for example, the target of a delegation that was refused).
async fn mask_event_references(
    store: &dyn SecretStore,
    event: &mut ServerEvent,
    secrets: &[String],
) {
    let fields = match event {
        ServerEvent::ToolStart {
            call_id,
            parent_call_id,
            ..
        }
        | ServerEvent::ToolProgress {
            call_id,
            parent_call_id,
            ..
        }
        | ServerEvent::ToolEnd {
            call_id,
            parent_call_id,
            ..
        } => [Some(call_id), parent_call_id.as_mut()],
        ServerEvent::DelegationStarted {
            target_agent_id, ..
        }
        | ServerEvent::DelegationCompleted {
            target_agent_id, ..
        } => [Some(target_agent_id), None],
        _ => return,
    };
    let changed: Vec<_> = fields
        .into_iter()
        .flatten()
        .filter_map(|field| {
            let mut masked = field.clone();
            mask_record_text(&mut masked, secrets).then_some((field, masked))
        })
        .collect();
    let keys = confirmed_keys(
        store,
        changed.iter().map(|(field, _)| field.to_string()).collect(),
    )
    .await;
    for (field, masked) in changed {
        if !keys.contains(field) {
            *field = masked;
        }
    }
}

fn mask_event_content(event: &mut ServerEvent, secrets: &[String]) {
    match event {
        ServerEvent::ToolPreparing { tool: content, .. }
        | ServerEvent::ToolArguments { content, .. }
        | ServerEvent::ToolProgress {
            message: content, ..
        } => {
            mask_record_text(content, secrets);
        }
        ServerEvent::ToolStart {
            tool,
            arguments,
            summary,
            ..
        } => {
            mask_record_text(tool, secrets);
            mask_payload(arguments, secrets);
            mask_optional_text(summary, secrets);
        }
        ServerEvent::ToolEnd {
            tool,
            result,
            admitted_as,
            ..
        } => {
            mask_admitted_call(admitted_as, secrets);
            mask_record_text(tool, secrets);
            mask_payload(result, secrets);
        }
        ServerEvent::MessageAppended { message, .. }
        | ServerEvent::RequestRecorded { message, .. }
        | ServerEvent::QueuedMessageSent { message, .. } => mask_message(message, secrets),
        ServerEvent::MessageQueued { queued, .. } => mask_queued_message(queued, secrets),
        ServerEvent::ContextAssembled { report, .. } => {
            swage_storage::mask_context_report(report, secrets);
        }
        ServerEvent::TurnComplete {
            structured_output, ..
        } => {
            mask_optional_payload(structured_output, secrets);
        }
        ServerEvent::OutputSchemaRetry { errors, .. } => mask_schema_errors(errors, secrets),
        ServerEvent::OutputSchemaFailed {
            errors,
            failure_message,
            ..
        } => {
            mask_schema_errors(errors, secrets);
            mask_record_text(failure_message, secrets);
        }
        ServerEvent::ProviderRetryStarted { provider, .. }
        | ServerEvent::ProviderRetrySettled { provider, .. } => {
            mask_record_text(provider, secrets);
        }
        ServerEvent::WorkflowRunStarted { event } => workflow::mask_run(&mut event.run, secrets),
        ServerEvent::WorkflowRunCompleted { event } => workflow::mask_run(&mut event.run, secrets),
        ServerEvent::WorkflowEntryStarted { event }
        | ServerEvent::WorkflowEntryCompleted { event } => {
            workflow::mask_entry(&mut event.entry, secrets)
        }
        ServerEvent::TurnFailed {
            message,
            provider_failure,
            ..
        } => {
            mask_record_text(message, secrets);
            if let Some(failure) = provider_failure {
                failure.mask(|text| {
                    mask_record_text(text, secrets);
                });
            }
        }
        ServerEvent::Error { message, .. }
        | ServerEvent::MessageRefused { message, .. }
        | ServerEvent::TurnInterrupted { message, .. }
        | ServerEvent::Shutdown { reason: message }
        | ServerEvent::ApprovalDecisionError { message, .. } => {
            mask_record_text(message, secrets);
        }
        ServerEvent::SkillsLoaded { names, .. } => {
            for name in names {
                mask_record_text(name, secrets);
            }
        }
        ServerEvent::SkillActivated {
            name,
            display_name,
            description,
            ..
        } => {
            for text in [name, display_name, description] {
                mask_record_text(text, secrets);
            }
        }
        ServerEvent::SkillAlreadyActive { name } | ServerEvent::SkillDeactivated { name } => {
            mask_record_text(name, secrets);
        }
        ServerEvent::ApprovalRequired {
            subject,
            alternatives,
            tool_name,
            tool_arguments,
            prompt,
            context,
            ..
        } => {
            for subject in std::iter::once(subject).chain(alternatives) {
                match subject {
                    QuestionSubject::ToolCall { tool, action } => {
                        // The action is an argument's value, as the model sent it.
                        let action_masked = action
                            .as_mut()
                            .is_some_and(|action| mask_record_text(action, secrets));
                        mask_record_text(tool, secrets) || action_masked
                    }
                    QuestionSubject::ToolVersion { tool, .. } => mask_record_text(tool, secrets),
                    QuestionSubject::Skill {
                        name, directory, ..
                    } => mask_record_text(name, secrets) | mask_record_text(directory, secrets),
                    QuestionSubject::Location { path, .. } => mask_record_text(path, secrets),
                    QuestionSubject::Site { host } => mask_record_text(host, secrets),
                    QuestionSubject::SignIn { site, .. } => mask_record_text(site, secrets),
                    QuestionSubject::Secret { name, site, .. } => {
                        mask_record_text(name, secrets) | mask_record_text(site, secrets)
                    }
                    QuestionSubject::Resource { resource } => mask_resource(resource, secrets),
                    QuestionSubject::ScheduleNeeds { needs, .. } => {
                        needs.iter_mut().fold(false, |masked, resource| {
                            mask_resource(resource, secrets) | masked
                        })
                    }
                    QuestionSubject::KeepChange { change } => mask_record_text(change, secrets),
                    QuestionSubject::Unsandboxed | QuestionSubject::Unrestricted => false,
                };
            }
            mask_optional_text(tool_name, secrets);
            mask_optional_payload(tool_arguments, secrets);
            mask_record_text(prompt, secrets);
            mask_optional_payload(context, secrets);
        }
        ServerEvent::ApprovalConfirmed { reason, .. } => mask_optional_text(reason, secrets),
        ServerEvent::Unknown {
            event_type,
            payload,
        } => {
            mask_record_text(event_type, secrets);
            mask_payload(payload, secrets);
        }
        // These events carry protocol state or record identities.
        ServerEvent::QueueRestored { inputs, .. } => {
            for queued in inputs {
                mask_queued_message(queued, secrets);
            }
        }
        ServerEvent::Token { .. }
        | ServerEvent::Reasoning { .. }
        | ServerEvent::Attached { .. }
        | ServerEvent::TurnReplayStarted { .. }
        | ServerEvent::TurnReplayEnded { .. }
        | ServerEvent::Heartbeat
        | ServerEvent::Subscribed { .. }
        | ServerEvent::Lagged { .. }
        | ServerEvent::SurfaceUpdated { .. }
        | ServerEvent::LibraryUpdated { .. }
        | ServerEvent::SchedulesChanged
        | ServerEvent::LoginsChanged
        | ServerEvent::WorkflowRunUpdated { .. }
        | ServerEvent::SessionUpdated { .. }
        | ServerEvent::SessionMaterialsChanged { .. }
        | ServerEvent::AgentDefinitionsChanged
        | ServerEvent::SettingsChanged
        | ServerEvent::ToolPreparationEnded
        | ServerEvent::ContextCompaction { .. }
        | ServerEvent::QueueDrained { .. }
        | ServerEvent::MessagesRemoved { .. }
        | ServerEvent::TurnStarted { .. }
        | ServerEvent::DelegationStarted { .. }
        | ServerEvent::DelegationCompleted { .. }
        | ServerEvent::Cancelled { .. }
        | ServerEvent::ApprovalExpired { .. }
        | ServerEvent::MessageAnswered { .. } => {}
    }
}

fn mask_schema_errors(errors: &mut [SchemaValidationError], secrets: &[String]) {
    for error in errors {
        mask_record_text(&mut error.path, secrets);
        mask_record_text(&mut error.message, secrets);
    }
}

fn mask_resource(resource: &mut Resource, secrets: &[String]) -> bool {
    match &mut resource.item {
        ResourceItem::Folder { path: text, .. }
        | ResourceItem::LocalService { path: text }
        | ResourceItem::Tool { name: text }
        | ResourceItem::Login { name: text, .. }
        | ResourceItem::Setting { name: text }
        | ResourceItem::Site { host: text } => mask_record_text(text, secrets),
        ResourceItem::AdministratorCommand { call } => {
            let swage_protocol::client::resource::AdministratorCommand {
                destination,
                command,
                script,
                login,
                ..
            } = call.as_mut();
            let mut changed = false;
            for text in command
                .iter_mut()
                .chain(destination)
                .chain(script)
                .chain(login)
            {
                changed |= mask_record_text(text, secrets);
            }
            changed
        }
        ResourceItem::Administrator | ResourceItem::Unconfined => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use swage_protocol::client::workflow::{
        WorkflowEntryEvent, WorkflowJournalEntry, WorkflowJournalEntryKind,
        WorkflowJournalEntryStatus, WorkflowJournalResult,
    };
    use uuid::Uuid;

    #[test]
    fn mask_event_content_covers_the_provider_notice_and_its_diagnostic() {
        let mut event = ServerEvent::TurnFailed {
            turn_id: Uuid::new_v4(),
            code: "agent_error".into(),
            message: "Cannot use private-value".into(),
            provider_failure: Some(swage_protocol::client::conversation::ProviderFailure {
                key_failure: true,
                stopped_by_plugin: false,
                provider_id: Some("provider-private-value".into()),
                model: "model-private-value".into(),
                cause: "Failed private-value".into(),
            }),
        };
        mask_event_content(&mut event, &["private-value".into()]);
        let frame = serde_json::to_string(&event).unwrap();
        assert!(!frame.contains("private-value"));
        assert_eq!(frame.matches("[REDACTED_SECRET]").count(), 4);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tool_end_masks_the_rewritten_invocation_and_result() {
        let store = swage_storage::SqliteStorage::in_memory().unwrap();
        let event = ServerEvent::ToolEnd {
            call_id: "call-1".into(),
            parent_call_id: None,
            tool: "original".into(),
            admitted_as: Some(swage_protocol::client::conversation::ToolInvocation {
                tool: "run-private-value".into(),
                arguments: json!({"items": [{"id": "private-value"}, "safe"]}),
            }),
            execution: None,
            result: json!({"output": "private-value"}),
            status: "success".into(),
            duration_ms: 1,
            truncated: false,
            total_bytes: None,
        };
        store
            .registered_secret_values()
            .replace(vec!["private-value".into()]);
        let frame = server_event_text(&store, event).await.unwrap();
        let frame: serde_json::Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(
            frame["admitted_as"],
            json!({
                "tool": "run-[REDACTED_SECRET]",
                "arguments": {"items": [{"id": "[REDACTED_SECRET]"}, "safe"]},
            })
        );
        assert_eq!(frame["result"]["output"], "[REDACTED_SECRET]");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_model_supplied_reference_without_a_record_is_masked() {
        let store = swage_storage::SqliteStorage::in_memory().unwrap();
        let secret = "invalid-secret-target";
        store
            .registered_secret_values()
            .replace(vec![secret.into()]);
        let event = ServerEvent::DelegationStarted {
            parent_turn_id: Uuid::new_v4(),
            child_turn_id: None,
            target_agent_id: secret.into(),
        };

        let frame = server_event_text(&store, event).await.unwrap();
        let ServerEvent::DelegationStarted {
            target_agent_id, ..
        } = serde_json::from_str(&frame).unwrap()
        else {
            panic!("expected a delegation start");
        };
        assert_eq!(target_agent_id, "[REDACTED_SECRET]");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn workflow_event_preserves_nested_discriminants_and_masks_its_payload() {
        let store = swage_storage::SqliteStorage::in_memory().unwrap();
        let now = chrono::Utc::now();
        let year = now.format("%Y").to_string();
        store.registered_secret_values().replace(vec![
            "workflow_entry_completed".into(),
            "workflow_call".into(),
            "completed".into(),
            year.clone(),
        ]);
        let event = ServerEvent::WorkflowEntryCompleted {
            event: WorkflowEntryEvent {
                run_id: Uuid::new_v4(),
                entry: WorkflowJournalEntry {
                    id: Uuid::new_v4(),
                    seq: 1,
                    completed_order: Some(1),
                    kind: WorkflowJournalEntryKind::WorkflowCall,
                    status: WorkflowJournalEntryStatus::Completed,
                    label: None,
                    request: json!({"user_text": format!("completed in {year}")}),
                    result: Some(WorkflowJournalResult::WorkflowCall {
                        output: json!({"kind": "workflow_call"}),
                    }),
                    error_message: None,
                    agent_call: None,
                    effect: None,
                    started_at: now,
                    completed_at: Some(now),
                },
            },
        };
        let frame = server_event_text(&store, event).await.unwrap();
        let ServerEvent::WorkflowEntryCompleted { event } = serde_json::from_str(&frame).unwrap()
        else {
            panic!("expected a workflow entry completion");
        };
        assert_eq!(event.entry.kind, WorkflowJournalEntryKind::WorkflowCall);
        assert_eq!(event.entry.status, WorkflowJournalEntryStatus::Completed);
        assert_eq!(event.entry.completed_at, Some(now));
        assert_eq!(
            event.entry.request,
            json!({"user_text": "[REDACTED_SECRET] in [REDACTED_SECRET]"})
        );
        assert_eq!(
            event.entry.result,
            Some(WorkflowJournalResult::WorkflowCall {
                output: json!({"kind": "[REDACTED_SECRET]"}),
            })
        );
    }
}
