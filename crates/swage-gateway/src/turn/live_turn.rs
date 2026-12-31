//! A running turn's work as the views open on its conversation are sent it.
//!
//! Two loops read a running agent's events: the coordinator's
//! (projection.rs) and a delegated child's (delegation.rs). Both show them
//! through [`LiveTurn`], so a conversation's reasoning, text and calls look
//! the same as they are written whoever started its turn. What a loop does
//! besides — records, endings — stays its own.

use std::collections::HashMap;
use std::sync::Arc;

use swage_agent::AgentEvent;
use swage_core::secret_masking::StreamMasking;
use swage_protocol::client::question::QuestionOwner;
use swage_protocol::client::websocket::ServerEvent;
use swage_storage::Storage;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::state::DEFAULT_MAX_REPLAY_TOOL_BYTES;

pub(crate) struct LiveTurn {
    events: mpsc::UnboundedSender<ServerEvent>,
    storage: Arc<dyn Storage>,
    /// The model the turn asked for, which a wait on its provider names.
    model_name: String,
    /// Hold possible matches before either the view or its replay sees them.
    reply: StreamMasking,
    reasoning: StreamMasking,
    previews: HashMap<u32, StreamMasking>,
    /// Only complete proposals can be matched to execution events.
    prepared: HashMap<String, u32>,
    preview_bytes_left: usize,
}

impl LiveTurn {
    /// Show a turn on `events`, which its conversation's views are sent
    /// (`turn_queue::deliver_turn_to_session`).
    pub(crate) fn new(
        events: mpsc::UnboundedSender<ServerEvent>,
        storage: Arc<dyn Storage>,
        model_name: &str,
    ) -> Self {
        Self {
            events,
            storage,
            model_name: model_name.to_owned(),
            reply: StreamMasking::default(),
            reasoning: StreamMasking::default(),
            previews: HashMap::new(),
            prepared: HashMap::new(),
            preview_bytes_left: DEFAULT_MAX_REPLAY_TOOL_BYTES,
        }
    }

    /// Show what `event` says of `turn_id`'s work, or hand it back where it
    /// is something to record or settle rather than to show.
    pub(crate) fn show(&mut self, turn_id: Uuid, event: AgentEvent) -> Option<AgentEvent> {
        self.end_previews(&event);
        if matches!(
            event,
            AgentEvent::ProviderRoundSettled { .. }
                | AgentEvent::ProviderRetryStarted { .. }
                | AgentEvent::TurnCompleted { .. }
                | AgentEvent::ProviderFailure(_)
                | AgentEvent::Error { .. }
        ) {
            self.flush_words();
        }
        let shown = match event {
            AgentEvent::ToolPreparing {
                index,
                name,
                arguments,
            } => {
                self.show_preparation(index, name, &arguments);
                return None;
            }
            AgentEvent::ToolPrepared { index, call_id } => {
                if self.previews.contains_key(&index) {
                    self.prepared.insert(call_id, index);
                }
                return None;
            }
            AgentEvent::Reasoning { content } => {
                let values = self.storage.registered_secret_values().current();
                let content = self.reasoning.push(&content, &values);
                if content.is_empty() {
                    return None;
                }
                ServerEvent::Reasoning { content }
            }
            AgentEvent::Token { content } => {
                let values = self.storage.registered_secret_values().current();
                let content = self.reply.push(&content, &values);
                if content.is_empty() {
                    return None;
                }
                ServerEvent::Token { content }
            }
            AgentEvent::ToolStart {
                call_id,
                tool_name,
                arguments,
                display_summary,
            } => ServerEvent::ToolStart {
                call_id,
                tool: tool_name,
                arguments,
                parent_call_id: None,
                summary: display_summary,
                began_ms_ago: None,
            },
            AgentEvent::ToolProgress { call_id, message } => ServerEvent::ToolProgress {
                call_id,
                message,
                parent_call_id: None,
            },
            AgentEvent::ToolEnd {
                admitted_as,
                execution,
                call_id,
                tool_name,
                result,
                status,
                duration_ms,
                parent_call_id,
            } => ServerEvent::ToolEnd {
                admitted_as,
                execution,
                call_id,
                tool: tool_name,
                result,
                status,
                duration_ms: duration_ms.unwrap_or(0),
                truncated: false,
                total_bytes: None,
                parent_call_id,
            },
            AgentEvent::OutputSchemaRetry {
                turn_id,
                attempt,
                max_retries,
                errors,
            } => ServerEvent::OutputSchemaRetry {
                turn_id,
                attempt,
                max_retries,
                errors,
            },
            // The client displays the provider field as the requested model.
            // A retry decorator's identity can still name the provider's
            // default.
            AgentEvent::ProviderRetryStarted {
                turn_id,
                attempt,
                max_retries,
                provider: _,
                wait_ms,
            } => ServerEvent::ProviderRetryStarted {
                turn_id,
                attempt,
                max_retries,
                provider: self.model_name.clone(),
                wait_ms,
            },
            AgentEvent::ProviderRetrySettled {
                turn_id,
                attempt,
                max_retries,
                provider: _,
                success,
            } => ServerEvent::ProviderRetrySettled {
                turn_id,
                attempt,
                max_retries,
                provider: self.model_name.clone(),
                success,
            },
            // The child's own turn does not exist yet, so none is named.
            AgentEvent::DelegationStarted {
                target_agent_id,
                task: _,
            } => ServerEvent::DelegationStarted {
                parent_turn_id: turn_id,
                child_turn_id: None,
                target_agent_id,
            },
            AgentEvent::DelegationCompleted {
                incomplete_reason,
                target_agent_id,
                success,
            } => ServerEvent::DelegationCompleted {
                incomplete_reason,
                parent_turn_id: turn_id,
                child_turn_id: None,
                target_agent_id,
                success,
            },
            AgentEvent::ApprovalRequired {
                approval_id,
                turn_id,
                agent_id,
                subject,
                alternatives,
                offered,
                tool_name,
                tool_arguments,
                hook_name,
                prompt,
                context,
                timeout_at,
                timeout_policy,
            } => {
                let owner = QuestionOwner::Turn(turn_id);
                ServerEvent::ApprovalRequired {
                    approval_id,
                    owner,
                    once_duration: subject.once_duration(
                        Some(owner),
                        Some(turn_id),
                        hook_name.as_deref(),
                    ),
                    agent_id,
                    subject,
                    alternatives,
                    offered,
                    tool_name,
                    tool_arguments,
                    prompt,
                    context,
                    timeout_at,
                    timeout_policy: timeout_policy.to_string(),
                }
            }
            AgentEvent::ApprovalConfirmed {
                approval_id,
                decision,
                reason,
            } => ServerEvent::ApprovalConfirmed {
                approval_id,
                decision: decision.to_string(),
                reason,
            },
            AgentEvent::ApprovalExpired {
                approval_id,
                timeout_policy,
            } => ServerEvent::ApprovalExpired {
                approval_id,
                timeout_policy: timeout_policy.to_string(),
            },
            event => return Some(event),
        };
        let _ = self.events.send(shown);
        None
    }

    // Keep each stream together across intervening provider notices.
    // Release its last harmless prefix when the round has ended.
    fn flush_words(&mut self) {
        let values = self.storage.registered_secret_values().current();
        let content = self.reasoning.finish(&values);
        if !content.is_empty() {
            let _ = self.events.send(ServerEvent::Reasoning { content });
        }
        let content = self.reply.finish(&values);
        if !content.is_empty() {
            let _ = self.events.send(ServerEvent::Token { content });
        }
    }

    /// Finish one preview before showing its execution. A gate can end
    /// a call without a start. Discard everything on an attempt boundary.
    fn end_previews(&mut self, event: &AgentEvent) {
        if let AgentEvent::ToolStart { call_id, .. } | AgentEvent::ToolEnd { call_id, .. } = event {
            if let Some(index) = self.prepared.remove(call_id) {
                self.previews.remove(&index);
                let _ = self
                    .events
                    .send(ServerEvent::ToolPreparationEnded { index: Some(index) });
            }
            return;
        }
        let discards = match event {
            AgentEvent::ProviderRoundSettled { .. } | AgentEvent::ProviderRetryStarted { .. } => {
                true
            }
            AgentEvent::ProviderAttempt { record, .. } => record.ended_at_ms.is_some(),
            _ => false,
        };
        if discards {
            self.preview_bytes_left = DEFAULT_MAX_REPLAY_TOOL_BYTES;
            self.prepared.clear();
            if !self.previews.is_empty() {
                self.previews.clear();
                let _ = self
                    .events
                    .send(ServerEvent::ToolPreparationEnded { index: None });
            }
        }
    }

    fn show_preparation(&mut self, index: u32, name: Option<String>, arguments: &str) {
        if let Some(tool) = name {
            self.previews.insert(index, StreamMasking::default());
            let _ = self.events.send(ServerEvent::ToolPreparing {
                index,
                tool,
                began_ms_ago: None,
            });
        }
        if self.preview_bytes_left == 0 || arguments.is_empty() {
            return;
        }
        // Interleaved calls each hold their own possible secret suffix.
        // Drop any tail at settlement. The complete, structured arguments
        // travel with the execution event only if the tool actually runs.
        let Some(mask) = self.previews.get_mut(&index) else {
            return;
        };
        let values = self.storage.registered_secret_values().current();
        let content = mask.push(arguments, &values);
        let content = if content.len() > self.preview_bytes_left {
            self.preview_bytes_left = 0;
            "… [Preview truncated]".to_owned()
        } else {
            self.preview_bytes_left -= content.len();
            content
        };
        if !content.is_empty() {
            let _ = self.events.send(ServerEvent::ToolArguments {
                index,
                content,
                replace: false,
            });
        }
    }
}

/// A child's work shown to nobody, for a test of what is recorded of it.
#[cfg(test)]
pub(crate) fn unwatched(state: &crate::state::AppState) -> LiveTurn {
    LiveTurn::new(
        mpsc::unbounded_channel().0,
        state.storage.clone(),
        "test-model",
    )
}

#[cfg(test)]
mod approval_tests;
