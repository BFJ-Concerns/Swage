//! Browser action receipts and the audit records they produce.

use std::sync::Arc;

use serde_json::json;
use swage_core::ToolError;
use swage_core::secret_masking::{mask_json_strings, mask_record_text};
use swage_storage::{NewAuditEvent, Storage};
use swage_tool::context::ToolContext;

use crate::browser::BrowserActionReceipt;
use crate::tool_executor::GatewayToolContext;

use super::BrowserArtifact;

/// Owns the call's audit write through success, failure or cancellation.
pub(super) struct BrowserAudit {
    storage: Option<Arc<dyn Storage>>,
    tool_name: String,
    action: Option<String>,
    session_id: Option<uuid::Uuid>,
    call_id: Option<String>,
    turn_id: Option<uuid::Uuid>,
    pub(super) receipt: BrowserActionReceipt,
    failed: bool,
}

impl BrowserAudit {
    pub(super) fn new(tool: &str, action: Option<&str>, ctx: &dyn ToolContext) -> Self {
        let storage = ctx
            .as_any()
            .downcast_ref::<GatewayToolContext>()
            .map(|gateway| Arc::clone(gateway.storage()));
        Self {
            storage,
            tool_name: tool.to_owned(),
            action: action.map(str::to_owned),
            session_id: ctx.session_id().parse().ok(),
            call_id: ctx.call_id().map(str::to_owned),
            turn_id: ctx.turn_id(),
            receipt: BrowserActionReceipt::default(),
            failed: false,
        }
    }

    pub(super) fn fail(&mut self, error: ToolError) -> ToolError {
        self.failed = true;
        error
    }

    fn event(&self, outcome: &str, artifacts: [Option<&str>; 2]) -> NewAuditEvent {
        let receipt = &self.receipt;
        let target = receipt.target.as_ref();
        let before = receipt.url_before.as_deref();
        let after = receipt.url_after.as_deref();
        let requested = receipt.url_requested.as_deref();
        let event_kind = match &self.action {
            Some(action) => format!("browser_{action}"),
            None => self.tool_name.clone(),
        };
        let (verb, attempt) = match self.action.as_deref() {
            Some("click") => ("clicked", "click"),
            Some("type") => ("typed into", "type into"),
            Some("select") => ("selected in", "select in"),
            Some("scroll") => ("scrolled", "scroll"),
            _ if self.tool_name == "browser_snapshot" => ("observed", "observe"),
            _ => ("opened", "open"),
        };
        let summary_verb = if outcome == "completed" || receipt.acknowledged {
            verb.to_owned()
        } else {
            format!("attempted to {attempt}")
        };
        let summary_url = match self.tool_name.as_str() {
            "browser_navigate" if outcome == "completed" || receipt.acknowledged => {
                after.or(requested)
            }
            "browser_navigate" => requested,
            "browser_snapshot" => after,
            _ => before,
        };
        let mut summary = match (target, summary_url) {
            (Some(target), Some(url)) => {
                format!(
                    "{summary_verb} \"{}\" — {}",
                    target.name,
                    host_for_summary(url)
                )
            }
            (Some(target), None) => format!("{summary_verb} \"{}\"", target.name),
            (None, Some(url)) => format!("{summary_verb} {url}"),
            (None, None) => summary_verb,
        };
        if outcome != "completed" {
            summary.push_str(&format!(" ({outcome})"));
        }
        NewAuditEvent {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: self.session_id,
            entity_kind: "browser".to_owned(),
            entity_id: "default".to_owned(),
            event_kind,
            summary,
            metadata: json!({
                "call_id": self.call_id,
                "turn_id": self.turn_id,
                "url_before": before,
                "url_requested": requested,
                "url_after": after,
                "title_after": receipt.title_after,
                "outcome": outcome,
                "acknowledged": (self.tool_name != "browser_snapshot").then_some(receipt.acknowledged),
                "ref": target.map(|target| &target.reference),
                "target_role": target.map(|target| &target.role),
                "target_name": target.map(|target| &target.name),
                "navigated": receipt.navigated,
                "artifacts": {"full_snapshot": artifacts[0], "screenshot": artifacts[1]},
            }),
        }
    }
}

impl Drop for BrowserAudit {
    fn drop(&mut self) {
        if !self.receipt.started {
            return;
        }
        let Some(storage) = self.storage.take() else {
            return;
        };
        let outcome = if self.failed { "failed" } else { "stopped" };
        let event = self.event(outcome, [None, None]);
        tokio::spawn(async move {
            if let Err(error) = store_browser_audit(storage.as_ref(), event).await {
                tracing::warn!(%error, "failed to record unfinished browser call");
            }
        });
    }
}

async fn store_browser_audit(
    storage: &dyn Storage,
    mut event: NewAuditEvent,
) -> Result<(), swage_core::error::StorageError> {
    let secrets = storage.registered_secret_values().current();
    mask_record_text(&mut event.summary, &secrets);
    mask_json_strings(&mut event.metadata, &secrets);
    storage.create_audit_event(event).await.map(drop)
}

pub(super) async fn finish_audit(
    mut record: BrowserAudit,
    full_snapshot: Option<BrowserArtifact>,
    screenshot: Option<BrowserArtifact>,
) -> Result<(Option<String>, Option<String>), ToolError> {
    let artifacts = [full_snapshot, screenshot];
    let paths = artifacts
        .each_ref()
        .map(|artifact| artifact.as_ref().map(|file| file.path.clone()));
    if let Some(storage) = record.storage.take() {
        let event = record.event("completed", paths.each_ref().map(|path| path.as_deref()));
        let audit_write = tokio::spawn(async move {
            store_browser_audit(storage.as_ref(), event).await?;
            commit_artifacts(artifacts);
            Ok::<_, swage_core::error::StorageError>(())
        });
        audit_write
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result.map_err(|error| error.to_string()))
            .map_err(|error| ToolError::ExecutionFailed {
                name: record.tool_name.clone(),
                message: format!("failed to record browser audit event: {error}"),
            })?;
    } else {
        commit_artifacts(artifacts);
    }
    let [full_snapshot, screenshot] = paths;
    Ok((full_snapshot, screenshot))
}

fn commit_artifacts(artifacts: [Option<BrowserArtifact>; 2]) {
    for artifact in artifacts.into_iter().flatten() {
        artifact.pending.commit();
    }
}

fn host_for_summary(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_else(|| url.to_string())
}
