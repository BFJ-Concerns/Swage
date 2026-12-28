//! The inbound hooks a turn's user content passes through before it is
//! recorded.
//!
//! Placed here because it has one responsibility a reader can hold without
//! the coordinator: dispatching `BeforeInbound` over the raw content and
//! returning the canonical content with the hooks that modified it, or the
//! refusal a blocking hook raised. Recording the inbound audit and failing
//! the turn on a refusal stay the coordinator's.

use tokio_util::sync::CancellationToken;

use crate::plugin::slot::InboundRewrite;

use super::{Arc, GatewayError, HookEvent, HookOutcome, HookRegistry};

#[derive(Debug, Clone)]
pub(crate) struct BeforeInboundDispatchResult {
    pub canonical_content: String,
    pub modified_by_hooks: Vec<String>,
    /// What each plugin's hook changed, in order.
    pub plugin_rewrites: Vec<InboundRewrite>,
}

/// How a message a hook refused is recorded, before the hook's own reason.
const HOOK_BLOCKED: &str = "BeforeInbound hook blocked inbound content: ";
const PLUGIN_VETOED: &str = "a plugin hook vetoed the inbound message: ";

fn map_hook_block(reason: String) -> GatewayError {
    GatewayError::ConfigError(format!("{HOOK_BLOCKED}{reason}"))
}

/// The hook's own reason, where a turn's recorded failure is that a hook
/// refused its message.
pub(crate) fn inbound_refusal_reason(failure: &str) -> Option<&str> {
    let reason = failure.strip_prefix("config error: ").unwrap_or(failure);
    if let Some(veto) = reason.strip_prefix(PLUGIN_VETOED) {
        // A plugin records its hook location first. Only that first label
        // belongs to Swage. A colon in the reason itself belongs to the plugin.
        return Some(veto.split_once(": ").map_or(veto, |(_, reason)| reason));
    }
    reason.strip_prefix(HOOK_BLOCKED)
}

pub(crate) async fn dispatch_before_inbound(
    hook_registry: Option<&Arc<HookRegistry>>,
    raw_content: &str,
) -> Result<BeforeInboundDispatchResult, GatewayError> {
    let Some(hook_registry) = hook_registry else {
        return Ok(BeforeInboundDispatchResult {
            canonical_content: raw_content.to_string(),
            modified_by_hooks: Vec::new(),
            plugin_rewrites: Vec::new(),
        });
    };

    let traced = hook_registry
        .dispatch_traced(HookEvent::BeforeInbound {
            content: raw_content.to_string(),
        })
        .await;

    match traced.outcome {
        HookOutcome::Continue => Ok(BeforeInboundDispatchResult {
            canonical_content: raw_content.to_string(),
            modified_by_hooks: traced.modified_by_hooks,
            plugin_rewrites: Vec::new(),
        }),
        HookOutcome::ContinueModified(modified) => match *modified {
            HookEvent::BeforeInbound { content } => Ok(BeforeInboundDispatchResult {
                canonical_content: content,
                modified_by_hooks: traced.modified_by_hooks,
                plugin_rewrites: Vec::new(),
            }),
            _ => Ok(BeforeInboundDispatchResult {
                canonical_content: raw_content.to_string(),
                modified_by_hooks: traced.modified_by_hooks,
                plugin_rewrites: Vec::new(),
            }),
        },
        HookOutcome::Block(reason) => Err(map_hook_block(reason)),
        HookOutcome::RequestApproval { .. } => Err(GatewayError::ConfigError(
            "BeforeInbound hooks cannot request approval".to_string(),
        )),
    }
}

/// Why an inbound message did not pass: it was refused — a registry hook
/// blocked it, or the turn's provider does not accept its attachments — or a
/// plugin hook the turn's revision attaches at `message_inbound` vetoed it.
/// The coordinator settles the two differently — a refused message stays in
/// the transcript, a vetoed one leaves an account in its place — so they are
/// told apart here.
pub(crate) enum InboundRefusal {
    Refused(GatewayError),
    Vetoed(GatewayError),
}

/// Pass `content` through every inbound hook the turn runs: the registry's
/// first, then the plugin hooks in order, each seeing the content the one
/// before left. Returns the canonical content and the hooks that rewrote it.
pub(crate) async fn pass_inbound_hooks(
    hook_registry: Option<&Arc<HookRegistry>>,
    plugin_hooks: &[(
        swage_protocol::client::turn_graph::HookMode,
        crate::plugin::slot::PluginSlot,
    )],
    content: &str,
    stop: &CancellationToken,
) -> Result<BeforeInboundDispatchResult, InboundRefusal> {
    let mut result = tokio::select! {
        biased;
        () = stop.cancelled() => return Err(InboundRefusal::Refused(admission_cancelled())),
        result = dispatch_before_inbound(hook_registry, content) => result.map_err(InboundRefusal::Refused)?,
    };
    if !plugin_hooks.is_empty() {
        let outcome = Box::pin(crate::plugin::slot::inbound_hooks(
            plugin_hooks,
            result.canonical_content.clone(),
        ))
        .await
        .map_err(|reason| {
            InboundRefusal::Vetoed(GatewayError::ConfigError(format!(
                "{PLUGIN_VETOED}{reason}"
            )))
        })?;
        result.canonical_content = outcome.content;
        result.modified_by_hooks.extend(
            outcome
                .rewrites
                .iter()
                .map(|rewrite| rewrite.plugin.clone()),
        );
        result.plugin_rewrites = outcome.rewrites;
    }
    if stop.is_cancelled() {
        return Err(InboundRefusal::Refused(admission_cancelled()));
    }
    Ok(result)
}

/// Cancel a storage operation still waiting to enter its write. Once the
/// SQLite operation enters its synchronous transaction it finishes as one write.
pub(super) async fn admission_write<T>(
    stop: &CancellationToken,
    write: impl std::future::Future<Output = Result<T, swage_core::StorageError>>,
) -> Result<T, GatewayError> {
    tokio::select! {
        biased;
        () = stop.cancelled() => Err(admission_cancelled()),
        result = write => result.map_err(GatewayError::from),
    }
}

pub(super) fn admission_cancelled() -> GatewayError {
    GatewayError::RuntimeError("turn cancelled during input admission".into())
}

/// Admit one message a drained queue recorded for the turn as it would have
/// been admitted sent directly: its attachments against the turn's provider,
/// then the inbound hooks.
pub(crate) async fn admit_queued_message(
    state: &crate::state::AppState,
    config: &swage_config::ResolvedConfig,
    session_id: uuid::Uuid,
    plugin_hooks: &[(
        swage_protocol::client::turn_graph::HookMode,
        crate::plugin::slot::PluginSlot,
    )],
    message: &swage_storage::Message,
    schedule_run: Option<uuid::Uuid>,
    stop: &CancellationToken,
) -> Result<BeforeInboundDispatchResult, InboundRefusal> {
    if let Some(run_id) = schedule_run {
        crate::schedule::admit_queued_run(state, run_id)
            .await
            .map_err(InboundRefusal::Refused)?;
    }
    let attachments =
        super::message_attachments(&message.attachments).map_err(InboundRefusal::Refused)?;
    super::admit_attachments(state, config, session_id, &attachments)
        .await
        .map_err(InboundRefusal::Refused)?;
    pass_inbound_hooks(
        state.hook_registry.as_ref(),
        plugin_hooks,
        &message.content,
        stop,
    )
    .await
}

#[cfg(test)]
mod refusal_tests;
#[cfg(test)]
mod rewrite_tests;
