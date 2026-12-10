//! Browser action receipts and the audit records they produce.

use std::sync::Arc;

use serde_json::{Value, json};
use swage_core::ToolError;
use swage_core::secret_masking::mask_json_strings;
use swage_storage::{NewAuditEvent, Storage};
use swage_tool::context::ToolContext;

use crate::browser::{BrowserActionAudit, BrowserActionReceipt, RefEntry, mask_browser_text};
use crate::tool_executor::GatewayToolContext;

use super::BrowserArtifact;

/// Once Chromium acknowledges an input, dropping the caller still records it.
/// The normal path records the same action with its final observation and
/// artifact paths. Either path hands the write off before awaiting anything.
pub(super) struct BrowserAudit {
    storage: Arc<dyn Storage>,
    tool_name: String,
    action: Option<String>,
    session_id: Option<uuid::Uuid>,
    call_id: Option<String>,
    turn_id: Option<uuid::Uuid>,
    pub(super) acknowledged: Option<BrowserActionReceipt>,
}

impl BrowserAudit {
    pub(super) fn new(tool: &str, action: Option<&str>, ctx: &dyn ToolContext) -> Option<Self> {
        let gateway = ctx.as_any().downcast_ref::<GatewayToolContext>()?;
        Some(Self {
            storage: Arc::clone(gateway.storage()),
            tool_name: tool.to_owned(),
            action: action.map(str::to_owned),
            session_id: ctx.session_id().parse().ok(),
            call_id: ctx.call_id().map(str::to_owned),
            turn_id: ctx.turn_id(),
            acknowledged: None,
        })
    }

    fn event(
        &self,
        before: Option<&str>,
        target: Option<&RefEntry>,
        observed: Option<&BrowserActionAudit>,
        artifacts: [Option<&str>; 2],
    ) -> NewAuditEvent {
        let url = observed.map(|audit| audit.url_after.as_str()).or(before);
        let event_kind = match &self.action {
            Some(action) => format!("browser_{action}"),
            None => self.tool_name.clone(),
        };
        let verb = match self.action.as_deref() {
            Some("click") => "clicked",
            Some("type") => "typed into",
            Some("select") => "selected in",
            Some("scroll") => "scrolled",
            _ => "opened",
        };
        let summary = match (target, url) {
            (Some(target), Some(url)) => {
                format!("{verb} \"{}\" — {}", target.name, host_for_summary(url))
            }
            (Some(target), None) => format!("{verb} \"{}\"", target.name),
            (None, Some(url)) => format!("{verb} {url}"),
            (None, None) => verb.to_string(),
        };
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
                "url_after": observed.map(|audit| &audit.url_after),
                "title_after": observed.map(|audit| &audit.title_after),
                "ref": target.map(|target| &target.reference),
                "target_role": target.map(|target| &target.role),
                "target_name": target.map(|target| &target.name),
                "navigated": observed.map(|audit| audit.navigated),
                "artifacts": {"full_snapshot": artifacts[0], "screenshot": artifacts[1]},
            }),
        }
    }
}

impl Drop for BrowserAudit {
    fn drop(&mut self) {
        let Some(receipt) = self.acknowledged.take() else {
            return;
        };
        let event = self.event(
            receipt.url_before.as_deref(),
            receipt.target.as_ref(),
            None,
            [None, None],
        );
        let storage = Arc::clone(&self.storage);
        tokio::spawn(async move {
            if let Err(error) = store_browser_audit(storage.as_ref(), event).await {
                tracing::warn!(%error, "failed to record acknowledged browser action");
            }
        });
    }
}

async fn store_browser_audit(
    storage: &dyn Storage,
    mut event: NewAuditEvent,
) -> Result<(), swage_core::error::StorageError> {
    let secrets = storage.registered_secret_values().current();
    mask_browser_text(&mut event.summary, &secrets);
    // Mask browser encodings in each text field, without discarding the
    // event's identity and other metadata when a URL needs masking.
    for key in [
        "url_before",
        "url_after",
        "title_after",
        "target_role",
        "target_name",
    ] {
        if let Some(text) = event.metadata[key].as_str() {
            let mut text = text.to_owned();
            if mask_browser_text(&mut text, &secrets) {
                event.metadata[key] = Value::String(text);
            }
        }
    }
    mask_json_strings(&mut event.metadata, &secrets);
    storage.create_audit_event(event).await.map(drop)
}

pub(super) async fn finish_audit(
    mut record: Option<BrowserAudit>,
    audit: BrowserActionAudit,
    full_snapshot: Option<BrowserArtifact>,
    screenshot: Option<BrowserArtifact>,
) -> Result<(Option<String>, Option<String>), ToolError> {
    let artifacts = [full_snapshot, screenshot];
    let paths = artifacts
        .each_ref()
        .map(|artifact| artifact.as_ref().map(|file| file.path.clone()));
    if let Some(record) = &mut record {
        let event = record.event(
            audit.url_before.as_deref(),
            audit.target.as_ref(),
            Some(&audit),
            paths.each_ref().map(|path| path.as_deref()),
        );
        let storage = Arc::clone(&record.storage);
        let audit_write = tokio::spawn(async move {
            store_browser_audit(storage.as_ref(), event).await?;
            commit_artifacts(artifacts);
            Ok::<_, swage_core::error::StorageError>(())
        });
        // The detached write owns the action record and its files now.
        record.acknowledged = None;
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
