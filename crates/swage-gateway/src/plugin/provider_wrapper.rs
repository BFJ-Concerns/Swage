//! The provider wrappers the install has placed, as its provider calls
//! meet them.
//!
//! `provider-calls.toml` in the data root
//! ([`swage_config::ProviderCallPlacement`]) lists the wrappers, read once
//! as the gateway starts. The gateway speaks for all of them as one
//! [`swage_provider::CallWrapper`], set on the `ProviderConfig` of every
//! adapter it builds (`startup::recorded_completion_adapter`, beneath
//! `RecordingProvider`, retry and failover), so each attempt of a turn's
//! round, of a completion a plugin asks for and of any other caller of
//! those adapters passes through it. A request passes the placed wrappers
//! in the order listed, and its reply passes them in reverse.
//!
//! For each wrapper the request is handed to the plugin's `request`
//! handler as a `ProviderCallRequest` and the reply to its `reply` handler
//! part by part (`PluginRuntime::wrapper_request`, `wrapper_reply`), under
//! one `call_id` and with the session and turn the call serves, read from
//! the completion attribution. The handlers are given a host that delivers
//! the package's secrets and nothing else, as a provider adapter's
//! translations are.
//!
//! # Whatever goes wrong, the call is stopped
//!
//! A placement that cannot be met — the plugin is not installed, serves
//! another revision than the one placed, did not load, or declares no such
//! wrapper — stops the call, and so does a handler that throws, is
//! terminated at a limit, or answers something that is not a decision. No
//! failure sends a request unwrapped or hands on a reply unread. The
//! reason then says what was wrong in words for the person, without the
//! script's own error text, which goes to the log.
//!
//! # How a stopped call is recorded and shown
//!
//! A stopped call leaves one [`STOPPED_EVENT`] in the audit record
//! ([`StoppedCall::event`]), written before the call's error is returned.
//! The completion it ended is recorded as any failed completion is, with
//! the same reason as its error. The caller is given
//! `ProviderError::CallStopped`, whose text is the reason: a turn ends on
//! it as it ends on a provider failure, with the reason shown in the
//! conversation; `swage.complete` hands it to the plugin that asked as a
//! `ProviderError`. The reason is the wrapper's own words and names no
//! plugin.
//!
//! A request a wrapper rewrote leaves one [`REWRITTEN_EVENT`] under the
//! same fields, with the body as sent in place of the reason, so the
//! record of a turn's provider request still says what left the machine.

#![expect(
    dead_code,
    reason = "the record's shape, used once the gateway's CallWrapper stops and rewrites calls"
)]

use serde_json::json;
use swage_storage::model::NewAuditEvent;
use uuid::Uuid;

/// The audit event kind of a provider call a placed wrapper stopped.
pub(crate) const STOPPED_EVENT: &str = "provider_call_stopped";

/// The audit event kind of a provider request a placed wrapper rewrote.
pub(crate) const REWRITTEN_EVENT: &str = "provider_call_rewritten";

/// Where in a call a wrapper stopped it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoppedAt {
    /// Before the request was sent: nothing left the machine.
    Request,
    /// While the reply was being read: the request had been sent.
    Reply,
}

/// A provider call a placed wrapper stopped, as the audit record keeps it.
#[derive(Debug, Clone)]
pub(crate) struct StoppedCall<'a> {
    pub call_id: Uuid,
    /// The placed wrapper: its plugin, its name and the revision placed.
    pub plugin: &'a str,
    pub wrapper: &'a str,
    pub revision: u32,
    /// The provider the call was for, by its configured id.
    pub provider: &'a str,
    /// Where the request was going, without credentials.
    pub url: &'a str,
    pub at: StoppedAt,
    pub reason: &'a str,
    pub session_id: Option<Uuid>,
    pub turn_id: Option<Uuid>,
}

impl StoppedCall<'_> {
    /// The event, with every registered secret value in `secret_values`
    /// masked out of it.
    pub(crate) fn event(&self, secret_values: &[String]) -> NewAuditEvent {
        let mut metadata = json!({
            "call_id": self.call_id,
            "wrapper": self.wrapper,
            "revision": self.revision,
            "provider": self.provider,
            "url": self.url,
            "stopped_at": match self.at {
                StoppedAt::Request => "request",
                StoppedAt::Reply => "reply",
            },
            "reason": self.reason,
            "turn_id": self.turn_id,
        });
        swage_core::secret_masking::mask_json_strings(&mut metadata, secret_values);
        NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: self.session_id,
            entity_kind: "plugin".to_owned(),
            entity_id: self.plugin.to_owned(),
            event_kind: STOPPED_EVENT.to_owned(),
            summary: format!("A call to provider {} was stopped", self.provider),
            metadata,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stopped_call_is_recorded_against_its_plugin_with_its_reason_masked() {
        let turn_id = Uuid::new_v4();
        let event = StoppedCall {
            call_id: Uuid::new_v4(),
            plugin: "sealed-calls",
            wrapper: "sealed",
            revision: 3,
            provider: "hosted",
            url: "https://hosted.example/v1/chat/completions",
            at: StoppedAt::Request,
            reason: "The evidence for hunter2 is stale.",
            session_id: None,
            turn_id: Some(turn_id),
        }
        .event(&["hunter2".to_owned()]);
        assert_eq!(event.event_kind, STOPPED_EVENT);
        assert_eq!(
            (event.entity_kind.as_str(), event.entity_id.as_str()),
            ("plugin", "sealed-calls")
        );
        assert_eq!(event.metadata["stopped_at"], "request");
        assert_eq!(event.metadata["revision"], 3);
        assert_eq!(event.metadata["turn_id"], json!(turn_id));
        let reason = event.metadata["reason"].as_str().expect("reason");
        assert!(reason.starts_with("The evidence for "), "{reason}");
        assert!(!reason.contains("hunter2"), "{reason}");
    }
}
