//! The run's read of the sources its workers captured.
//!
//! The read is a grant a workflow carries. It is resolved again from the
//! recorded workflow on every launch, and the read itself is journalled as
//! an entry of the run.

use serde_json::Value;
use swage_storage::WorkflowRunRecord;
use uuid::Uuid;

use super::internal;
use super::resolution::resolve_workflow_by_id;

use crate::error::ApiError;
use crate::state::AppState;

pub(super) async fn complete_captured_sources(
    state: &AppState,
    run_id: Uuid,
    topic_id: Uuid,
    entry_id: Uuid,
) -> Result<Value, String> {
    let scopes = state
        .storage
        .list_workflow_journal(run_id)
        .await
        .map_err(|error| error.to_string())?
        .into_iter()
        .filter(|entry| entry.kind == "agent_call")
        .map(|entry| entry.id.to_string())
        .collect();
    let sources = state
        .storage
        .list_source_captures_by_scopes(topic_id, scopes)
        .await
        .map_err(|error| error.to_string())?
        .into_iter()
        .filter_map(|capture| {
            capture.origin.url.map(
                |url| serde_json::json!({"url": url, "observation_id": capture.observation_id}),
            )
        })
        .collect::<Vec<_>>();
    let result = serde_json::json!({"sources": sources});
    state
        .complete_workflow_journal_entry(entry_id, result.clone())
        .await
        .map_err(|error| error.to_string())?;
    Ok(result)
}

/// Re-resolve this observable store-read grant from the persisted authority
/// root before every launch, so a replay cannot acquire fresh read authority.
pub(super) async fn captured_sources_grant_for_run(
    state: &AppState,
    record: &WorkflowRunRecord,
) -> Result<bool, ApiError> {
    if let Some(version_id) = record.script_version_id {
        let Some(version) = state
            .storage
            .get_workflow_script_version(version_id)
            .await
            .map_err(internal)?
        else {
            return Ok(false);
        };
        return Ok(state
            .storage
            .get_workflow_script(version.script_id)
            .await
            .map_err(internal)?
            .is_some_and(|script| script.captured_sources_grant));
    }

    let Some(id) = record.script_id else {
        return Ok(false);
    };
    Ok(resolve_workflow_by_id(state, id, None)
        .await
        .map_err(internal)?
        .is_some_and(|workflow| workflow.captured_sources_grant))
}

#[cfg(test)]
mod tests;
