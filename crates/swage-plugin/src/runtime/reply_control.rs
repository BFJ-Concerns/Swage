//! Invocation of a declared control on a stored assistant reply.

use std::sync::Arc;

use serde::Serialize;
use swage_protocol::client::plugin::{PluginReplyControl, ReplyControlResult};
use uuid::Uuid;

use super::{InvocationContext, InvocationKind, PluginError, PluginHost, PluginRuntime};

/// Input assembled by the gateway for the enabled revision. Only `text`
/// comes from the submitted form. Settings belong to the serving plugin.
#[derive(Debug, Serialize)]
pub struct ReplyControlInput {
    pub message_id: Uuid,
    pub content: String,
    pub text: Option<String>,
}

impl PluginRuntime {
    /// The gateway supplies the control from the active manifest and the
    /// host for the reply's session. A returned message is display data.
    pub async fn invoke_reply_control(
        &self,
        control: &PluginReplyControl,
        input: &ReplyControlInput,
        context: &InvocationContext,
        host: Arc<dyn PluginHost>,
    ) -> Result<ReplyControlResult, PluginError> {
        if control.text_label.is_none() && input.text.is_some() {
            return Err(PluginError::Script(format!(
                "reply control '{}' takes no text",
                control.name
            )));
        }
        let result: serde_json::Value = self
            .invoke(
                InvocationKind::ReplyControl,
                &control.name,
                input,
                Some((context, host)),
            )
            .await?;
        serde_json::from_value(result).map_err(|error| {
            PluginError::Script(format!(
                "invalid result from reply control '{}': {error}",
                control.name
            ))
        })
    }
}
