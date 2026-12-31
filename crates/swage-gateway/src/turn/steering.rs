//! A correction stays in the ordinary queue, addressed to one particular
//! turn. If no request takes it, that queue's normal hand-off still owns it.
//! A turn asks only while it can accept input, including a hosted program
//! that has established it can correlate messages with this turn.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use swage_agent::context::TurnExecutionContext;
use swage_agent::request_input::{Arrival, InputOffer, InputOrigin, RequestInputs};
use swage_config::{Protocol, ResolvedConfig};
use swage_storage::MessageOrigin;
use tokio::sync::{Mutex, mpsc};

use super::{AgentError, AppState, ChatMessage, GatewayError, ServerEvent, Uuid};

pub(crate) struct Corrections {
    state: AppState,
    config: ResolvedConfig,
    events: mpsc::UnboundedSender<ServerEvent>,
    available: AtomicBool,
    // The loop can already be preparing the following request while the
    // previous one is still being recorded. Don't re-admit the same row,
    // even if compaction has since removed it from the working context.
    visited: Mutex<HashMap<Uuid, Option<Arrival>>>,
    offered: AtomicBool,
}

impl Corrections {
    pub(crate) fn for_turn(
        state: &AppState,
        config: &ResolvedConfig,
        events: &mpsc::UnboundedSender<ServerEvent>,
    ) -> Option<Arc<Self>> {
        // A custom adapter can translate the whole request to its own
        // format. Without evidence of receipt it would run a message twice.
        match config.default_provider_protocol() {
            Protocol::Plugin => None,
            Protocol::OpenAi
            | Protocol::OpenAiResponses
            | Protocol::OpenRouter
            | Protocol::Google
            | Protocol::Anthropic
            | Protocol::ClaudeSubscription
            | Protocol::Antigravity
            | Protocol::Codex => Some(Arc::new(Self {
                state: state.clone(),
                config: config.clone(),
                events: events.clone(),
                available: AtomicBool::new(false),
                visited: Mutex::default(),
                offered: AtomicBool::new(false),
            })),
        }
    }

    /// The snapshot and the round's ending can establish receipt in either
    /// order. Announce only rows whose move out of the queue has committed.
    async fn announce(
        &self,
        session_id: Uuid,
        turn_id: Uuid,
        announced: &mut HashSet<Uuid>,
    ) -> Result<(), GatewayError> {
        if !self.offered.load(Ordering::Acquire) {
            return Ok(());
        }
        let storage = self.state.storage.as_ref();
        let newly_received: HashSet<_> = storage
            .steering_receipts(&[turn_id])
            .await?
            .into_iter()
            .filter_map(|receipt| match receipt.offer.origin {
                InputOrigin::Person { queued_id } if !announced.contains(&queued_id) => {
                    Some(queued_id)
                }
                _ => None,
            })
            .collect();
        if newly_received.is_empty() {
            return Ok(());
        }
        let Some(turn) = storage.get_turn(turn_id).await? else {
            return Ok(());
        };
        let mut rows = storage.list_messages_by_thread(turn.thread_id).await?;
        rows.retain(|message| message.turn_id == Some(turn_id));
        let views = crate::service::recorded_turn_message_views(storage, turn, rows).await?;
        // The preceding request now carries the work that came before
        // this correction. Update it on live pages as well as on reload.
        for (index, message) in views.iter().enumerate() {
            if message.role != "user" || message.origin != MessageOrigin::User {
                continue;
            }
            if newly_received.contains(&message.id) {
                let _ = self.events.send(ServerEvent::QueuedMessageSent {
                    session_id,
                    queued_id: message.id,
                    message: message.clone(),
                });
                announced.insert(message.id);
            } else if !views
                .get(index + 1)
                .is_some_and(|next| newly_received.contains(&next.id))
            {
                continue;
            }
            let _ = self.events.send(ServerEvent::RequestRecorded {
                session_id,
                message: message.clone(),
            });
        }
        Ok(())
    }
}

pub(super) async fn announce(
    source: Option<&Corrections>,
    session_id: Uuid,
    turn_id: Uuid,
    announced: &mut HashSet<Uuid>,
) {
    if let Some(source) = source
        && let Err(error) = source.announce(session_id, turn_id, announced).await
    {
        tracing::warn!(%error, %turn_id, "could not announce the messages received during the turn");
    }
}

#[async_trait::async_trait]
impl RequestInputs for Corrections {
    async fn pending(
        &self,
        execution: &TurnExecutionContext,
        _round: usize,
        messages: &[ChatMessage],
    ) -> Result<Vec<Arrival>, AgentError> {
        if !self.available.swap(true, Ordering::Relaxed) {
            let _ = self.events.send(ServerEvent::SteeringAvailable {
                turn_id: execution.turn_id,
                thread_id: execution.thread_id,
            });
        }
        let queued = {
            // Every listener must see the arrival before its receipt.
            let _arrivals = self.state.queue_arrivals.lock().await;
            self.state
                .storage
                .pending_steers(execution.session_id, execution.thread_id, execution.turn_id)
                .await?
        };
        let mut arrivals = Vec::new();
        for input in queued {
            if input.thread_id != execution.thread_id
                || input.turn_options.as_ref().and_then(|o| o.steer_turn_id)
                    != Some(execution.turn_id)
                || input.origin != MessageOrigin::User
                || !input.attended
                || !input.skill_names.is_empty()
                || input
                    .requested_model
                    .as_ref()
                    .is_some_and(|model| model != &self.config.models.default)
            {
                continue;
            }
            // A wrapper can omit an arrival in one request while the
            // agent retains it for the next. Keep recording offers while
            // those exact parts survive, without reinserting a removed row.
            let mut visited = self.visited.lock().await;
            if let Some(previous) = visited.get(&input.id) {
                if let Some(arrival) = previous
                    && messages.contains(arrival.message())
                {
                    arrivals.push(arrival.clone());
                }
                continue;
            }
            let attachments = super::message_attachments(&input.attachments)
                .map_err(|e| AgentError::InvalidConfig(e.to_string()))?;
            // A refusal or rewrite needs normal admission and its own
            // account. Leave the row to the queue instead of sending raw
            // words past a hook or failing the work already under way.
            if super::admit_attachments(
                &self.state,
                &self.config,
                execution.session_id,
                &attachments,
            )
            .await
            .is_err()
                || !matches!(
                    super::dispatch_before_inbound(self.state.hook_registry.as_ref(), &input.content).await,
                    Ok(result) if result.canonical_content == input.content
                )
            {
                visited.insert(input.id, None);
                continue;
            }
            let arrival = Arrival::new(
                InputOrigin::Person {
                    queued_id: input.id,
                },
                input.created_at,
                super::content_parts(input.content, &attachments),
            );
            visited.insert(input.id, Some(arrival.clone()));
            arrivals.push(arrival);
        }
        Ok(arrivals)
    }

    async fn offered(&self, offers: Vec<InputOffer>) -> Result<(), AgentError> {
        self.state.storage.offer_steering(offers).await?;
        self.offered.store(true, Ordering::Release);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
