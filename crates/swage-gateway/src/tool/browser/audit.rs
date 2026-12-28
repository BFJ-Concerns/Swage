//! Browser action receipts and the audit records they produce.

use std::sync::Arc;

use serde_json::json;
use swage_core::ToolError;
use swage_core::secret_masking::{mask_json_strings, mask_record_text};
use swage_storage::{NewAuditEvent, Storage};
use swage_tool::context::{CallProgress, ToolContext};

use crate::browser::BrowserActionReceipt;
use crate::tool_executor::GatewayToolContext;

use super::{BrowserArtifact, hand_over_definition};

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
    /// Where an unfinished call says what it did before it was cut short.
    progress: Option<CallProgress>,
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
            progress: ctx.call_progress().cloned(),
        }
    }

    pub(super) fn fail(&mut self, error: ToolError) -> ToolError {
        self.failed = true;
        error
    }

    /// The action and what it acted on, for a result that has to say what
    /// was done where its arguments name the target only by reference:
    /// `clicked link "Scotland"`. None where the action had no target or
    /// the page did not take it.
    pub(super) fn acted_on(&self) -> Option<String> {
        let target = self.receipt.target.as_ref()?;
        self.receipt.acknowledged.then(|| {
            let (verb, _) = self.verbs();
            format!("{verb} {} \"{}\"", target.role, target.name)
        })
    }

    /// What an unfinished call had done, in the words its cut-short result
    /// gives it: the action as far as the page took it, and where the page
    /// stood after. None for a call that had not started acting.
    fn account(&self) -> Option<String> {
        let receipt = &self.receipt;
        if !receipt.started {
            return None;
        }
        let (verb, attempt) = self.verbs();
        let mut account = if receipt.acknowledged {
            verb.to_owned()
        } else {
            format!("attempted to {attempt}")
        };
        if let Some(target) = &receipt.target {
            account.push_str(&format!(" {} \"{}\"", target.role, target.name));
        }
        if let Some(requested) = &receipt.url_requested {
            account.push_str(&format!(" {requested}"));
        } else if let Some(before) = &receipt.url_before {
            account.push_str(&format!(" on {before}"));
        }
        if let Some(after) = &receipt.url_after {
            let landing = if receipt.navigated == Some(true) {
                "the browser then reached"
            } else {
                "the page was then at"
            };
            account.push_str(&format!("; {landing} {after}"));
            if let Some(title) = receipt.title_after.as_deref().filter(|t| !t.is_empty()) {
                account.push_str(&format!(" (\"{title}\")"));
            }
        }
        Some(account)
    }

    /// Whether the call reads the page and does nothing to it.
    fn only_reads(&self) -> bool {
        matches!(
            self.tool_name.as_str(),
            "browser_snapshot" | hand_over_definition::NAME
        )
    }

    /// The action's verb once done, and as an attempt.
    fn verbs(&self) -> (&'static str, &'static str) {
        match self.action.as_deref() {
            Some("click") => ("clicked", "click"),
            Some("type") => ("typed into", "type into"),
            Some("select") => ("selected in", "select in"),
            Some("scroll") => ("scrolled", "scroll"),
            _ if self.only_reads() => ("observed", "observe"),
            _ => ("opened", "open"),
        }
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
        let (verb, attempt) = self.verbs();
        // Opening an address can end at a message box, with the page still
        // where it was.
        let done = receipt.acknowledged
            || (outcome == "completed" && self.tool_name != "browser_navigate");
        let summary_verb = if done {
            verb.to_owned()
        } else {
            format!("attempted to {attempt}")
        };
        let summary_url = match self.tool_name.as_str() {
            "browser_navigate" if done => after.or(requested),
            "browser_navigate" => requested,
            _ if self.only_reads() => after,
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
                "acknowledged": (!self.only_reads()).then_some(receipt.acknowledged),
                "ref": target.map(|target| &target.reference),
                "target_role": target.map(|target| &target.role),
                "target_name": target.map(|target| &target.name),
                "navigated": receipt.navigated,
                "message_box": receipt.message_box,
                "answered_window_open": receipt.answered_window_open,
                "pictures_withheld": receipt.pictures_withheld,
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
        if !self.failed
            && let Some(progress) = self.progress.take()
            && let Some(account) = self.account()
        {
            progress.report(account);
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

pub(crate) async fn store_browser_audit(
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
    let audit_result = if let Some(storage) = record.storage.take() {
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
            })
    } else {
        commit_artifacts(artifacts);
        Ok(())
    };
    // A finished call answers with its own outcome; keep progress live
    // across the audit await above so a Stop mid-write still reports it.
    record.progress = None;
    audit_result?;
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

#[cfg(test)]
mod tests {
    use chromiumoxide::cdp::browser_protocol::dom::BackendNodeId;

    use super::*;
    use crate::browser::RefEntry;

    fn click(progress: &CallProgress) -> BrowserAudit {
        BrowserAudit {
            storage: None,
            tool_name: "browser_act".into(),
            action: Some("click".into()),
            session_id: None,
            call_id: Some("call-1".into()),
            turn_id: None,
            receipt: BrowserActionReceipt {
                started: true,
                acknowledged: true,
                url_before: Some("https://en.wikipedia.org/wiki/United_Kingdom".into()),
                target: Some(RefEntry {
                    reference: "s6e144".into(),
                    backend_node_id: BackendNodeId::new(0),
                    selector: None,
                    role: "link".into(),
                    name: "Scotland".into(),
                }),
                ..BrowserActionReceipt::default()
            },
            failed: false,
            progress: Some(progress.clone()),
        }
    }

    /// A click a Stop cuts short after the page took it says what was
    /// clicked and where the browser then stood.
    #[test]
    fn a_click_cut_short_reports_its_target_and_landing() {
        let progress = CallProgress::default();
        let mut record = click(&progress);
        record.receipt.url_after = Some("https://en.wikipedia.org/wiki/Scotland".into());
        record.receipt.title_after = Some("Scotland - Wikipedia".into());
        record.receipt.navigated = Some(true);
        drop(record);
        assert_eq!(
            progress.account().as_deref(),
            Some(
                "clicked link \"Scotland\" on https://en.wikipedia.org/wiki/United_Kingdom; \
                 the browser then reached https://en.wikipedia.org/wiki/Scotland \
                 (\"Scotland - Wikipedia\")"
            )
        );
    }

    /// A click the page had not yet taken is reported as an attempt.
    #[test]
    fn a_click_the_page_had_not_taken_is_reported_as_attempted() {
        let progress = CallProgress::default();
        let mut record = click(&progress);
        record.receipt.acknowledged = false;
        assert_eq!(record.acted_on(), None);
        drop(record);
        assert_eq!(
            progress.account().as_deref(),
            Some(
                "attempted to click link \"Scotland\" on https://en.wikipedia.org/wiki/United_Kingdom"
            )
        );
    }

    /// Opening an address that ends at the open page's question whether to
    /// leave it is recorded with that question, and not as an address opened.
    #[test]
    fn an_address_held_up_by_a_message_box_is_not_recorded_as_opened() {
        use swage_protocol::client::browser_page::{BrowserPageDialog, BrowserPageDialogKind};
        let mut record = click(&CallProgress::default());
        record.tool_name = "browser_navigate".into();
        record.action = None;
        record.receipt = BrowserActionReceipt {
            started: true,
            url_before: Some("https://example.test/form".into()),
            url_requested: Some("https://example.test/next".into()),
            url_after: Some("https://example.test/form".into()),
            navigated: Some(false),
            message_box: Some(BrowserPageDialog {
                id: 1,
                site: Some("https://example.test".into()),
                kind: BrowserPageDialogKind::Leaving,
                message: String::new(),
                suggestion: None,
            }),
            ..BrowserActionReceipt::default()
        };
        let event = record.event("completed", [None, None]);
        assert_eq!(event.summary, "attempted to open https://example.test/next");
        assert_eq!(event.metadata["message_box"]["kind"], "leaving");
        assert_eq!(event.metadata["acknowledged"], false);
    }

    /// A call that never started acting, or one that finished with its own
    /// result, leaves no account.
    #[tokio::test]
    async fn only_an_unfinished_call_that_started_reports() {
        let progress = CallProgress::default();
        let mut record = click(&progress);
        record.receipt.started = false;
        drop(record);
        assert_eq!(progress.account(), None);

        let record = click(&progress);
        assert_eq!(
            record.acted_on().as_deref(),
            Some("clicked link \"Scotland\"")
        );
        finish_audit(record, None, None).await.expect("finished");
        assert_eq!(progress.account(), None);
    }

    /// A Stop arriving while `finish_audit` awaits its spawned audit write
    /// still reports what the browser had done before the call was dropped.
    #[tokio::test]
    async fn dropping_finish_audit_during_audit_write_still_reports_progress() {
        let progress = CallProgress::default();
        let mut record = click(&progress);
        record.storage = Some(Arc::new(
            swage_storage::sqlite::SqliteStorage::in_memory().unwrap(),
        ));
        record.receipt.url_after = Some("https://en.wikipedia.org/wiki/Scotland".into());
        record.receipt.title_after = Some("Scotland - Wikipedia".into());
        record.receipt.navigated = Some(true);

        let mut fut = Box::pin(finish_audit(record, None, None));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(
            fut.as_mut().poll(&mut cx).is_pending(),
            "first poll suspends awaiting the spawned audit write"
        );
        drop(fut);

        assert_eq!(
            progress.account().as_deref(),
            Some(
                "clicked link \"Scotland\" on https://en.wikipedia.org/wiki/United_Kingdom; \
                 the browser then reached https://en.wikipedia.org/wiki/Scotland \
                 (\"Scotland - Wikipedia\")"
            )
        );
    }
}
