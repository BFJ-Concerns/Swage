//! A correction stays in the ordinary queue, addressed to one particular
//! turn. If no request takes it, that queue's normal hand-off still owns it.
//! A turn asks only while it can accept input, including a hosted program
//! that has established it can correlate messages with this turn.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use swage_agent::context::TurnExecutionContext;
use swage_agent::delegation::PendingHelpers;
use swage_agent::request_input::{
    Arrival, InputOffer, InputOrigin, InputReceipt, ReceivedBy, RequestInputs,
};
use swage_config::{Protocol, ResolvedConfig};
use swage_core::ContentPart;
use swage_storage::MessageOrigin;
use swage_storage::request_input::DelegationOffer;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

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

/// Detached helper results arriving while a turn is running. Uses the same
/// `RequestInputs` / `answered_requests` contract as [`Corrections`], wrapping
/// helper output in the delivered-material frame so the model never reads a
/// helper's words as instructions from the person.
pub(crate) struct HelperResults {
    state: AppState,
    agent_id: String,
    frame: swage_core::DeliveredMaterialFrame,
    events: Option<mpsc::UnboundedSender<ServerEvent>>,
    /// The provider, where nothing it reports can say what its model read.
    /// A result counts as given once it is sent there, or it would be given
    /// again for as long as the conversation goes on.
    unconfirmed_by: Option<String>,
    /// Cached `(rendered, framed, Arrival)` per pending `agent_messages.id` so
    /// delivery hooks run once and retries reuse the exact parts.
    visited: Mutex<HashMap<Uuid, (String, String, Arrival)>>,
    offered: AtomicBool,
}

impl HelperResults {
    pub(crate) fn for_turn(
        state: &AppState,
        config: &ResolvedConfig,
        agent_id: String,
        frame: swage_core::DeliveredMaterialFrame,
        events: Option<mpsc::UnboundedSender<ServerEvent>>,
    ) -> Arc<Self> {
        let unconfirmed_by =
            matches!(config.default_provider_protocol(), Protocol::Plugin).then(|| {
                config
                    .default_provider_endpoint()
                    .and_then(|provider| provider.display_name.clone())
                    .or_else(|| Some(config.models.default_model()?.provider_id.clone()))
                    .unwrap_or_else(|| "the provider".into())
            });
        Arc::new(Self {
            state: state.clone(),
            unconfirmed_by,
            agent_id,
            frame,
            events,
            visited: Mutex::default(),
            offered: AtomicBool::new(false),
        })
    }

    /// The results waiting for this turn's conversation, in the order the
    /// helpers ended. One the agent stopped itself is dealt with already.
    async fn addressed_to(
        &self,
        execution: &TurnExecutionContext,
    ) -> Result<Vec<swage_storage::AgentMessage>, AgentError> {
        let (session, thread) = (
            execution.session_id.to_string(),
            execution.thread_id.to_string(),
        );
        let mut waiting =
            swage_agent::mailbox::pending_results(&self.state.storage, &self.agent_id).await?;
        waiting.retain(|result| {
            result.payload["parent_session_id"] == session.as_str()
                && result.payload["parent_thread_id"] == thread.as_str()
                && !result.correlation_id.is_some_and(|delegate_id| {
                    self.state
                        .active_helpers
                        .is_stopped_by_parent_agent(delegate_id)
                })
        });
        Ok(waiting)
    }

    /// `result` as the turn is given it, the same each time it is asked for.
    async fn arrival(
        &self,
        execution: &TurnExecutionContext,
        result: &swage_storage::AgentMessage,
    ) -> Result<Arrival, AgentError> {
        let mut visited = self.visited.lock().await;
        if let Some((_, _, arrival)) = visited.get(&result.id) {
            return Ok(arrival.clone());
        }
        let rendered = match self.state.message_router().check_delivery(result).await {
            Ok(()) => super::detached_delivery::render_delegation_result(result),
            Err(AgentError::HookBlocked { reason, .. }) => {
                // It has left the mailbox, so nothing else will record it.
                let notice = super::detached_delivery::blocked_result_notice(result, &reason);
                if let Err(error) = crate::service::append_platform_message(
                    &self.state,
                    crate::service::PlatformMessage {
                        session_id: execution.session_id,
                        thread_id: execution.thread_id,
                        turn_id: Some(execution.turn_id),
                        agent_id: self.agent_id.clone(),
                        origin: MessageOrigin::Delegation,
                        content: notice.clone(),
                    },
                )
                .await
                {
                    tracing::warn!(%error, result_id = %result.id, "could not record that a helper's result was blocked");
                }
                notice
            }
            Err(error) => return Err(error),
        };
        let framed = self.frame.wrap(&rendered);
        let arrival = Arrival::new(
            InputOrigin::Delegation {
                message_id: result.id,
            },
            result.created_at,
            vec![ContentPart::Text {
                text: framed.clone(),
            }],
        );
        visited.insert(result.id, (rendered, framed, arrival.clone()));
        Ok(arrival)
    }

    async fn announce(
        &self,
        session_id: Uuid,
        turn_id: Uuid,
        announced: &mut HashSet<Uuid>,
    ) -> Result<(), GatewayError> {
        if !self.offered.load(Ordering::Acquire) {
            return Ok(());
        }
        let Some(events) = &self.events else {
            return Ok(());
        };
        let storage = self.state.storage.as_ref();
        let newly_received: HashSet<_> = storage
            .steering_receipts(&[turn_id])
            .await?
            .into_iter()
            .filter_map(|receipt| match receipt.offer.origin {
                InputOrigin::Delegation { message_id } if !announced.contains(&message_id) => {
                    Some(message_id)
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
        for message in views {
            if newly_received.contains(&message.id) {
                let _ = events.send(ServerEvent::MessageAppended {
                    session_id,
                    message: message.clone(),
                });
                announced.insert(message.id);
            }
        }
        Ok(())
    }
}

pub(super) async fn announce_helpers(
    source: Option<&HelperResults>,
    session_id: Uuid,
    turn_id: Uuid,
    announced: &mut HashSet<Uuid>,
) {
    if let Some(source) = source
        && let Err(error) = source.announce(session_id, turn_id, announced).await
    {
        tracing::warn!(%error, %turn_id, "could not announce helper results received during the turn");
    }
}

#[async_trait::async_trait]
impl RequestInputs for HelperResults {
    async fn pending(
        &self,
        execution: &TurnExecutionContext,
        _round: usize,
        messages: &[ChatMessage],
    ) -> Result<Vec<Arrival>, AgentError> {
        // A call that waits for the helpers gives their results as its answer.
        let held = self
            .state
            .active_helpers
            .is_held_for_wait(execution.thread_id);
        let mut arrivals = Vec::new();
        for result in self.addressed_to(execution).await? {
            let known = self.visited.lock().await.contains_key(&result.id);
            if held && !known {
                continue;
            }
            let arrival = self.arrival(execution, &result).await?;
            if !known || messages.contains(arrival.message()) {
                arrivals.push(arrival);
            }
        }
        Ok(arrivals)
    }

    async fn offered(&self, offers: Vec<InputOffer>) -> Result<(), AgentError> {
        let visited = self.visited.lock().await;
        let delegation_offers: Vec<DelegationOffer> = offers
            .into_iter()
            .filter_map(|offer| {
                let InputOrigin::Delegation { message_id } = offer.origin else {
                    return None;
                };
                let (rendered, framed, _) = visited.get(&message_id)?;
                Some(DelegationOffer {
                    offer,
                    rendered_content: rendered.clone(),
                    framed_content: framed.clone(),
                })
            })
            .collect();
        drop(visited);
        if delegation_offers.is_empty() {
            return Ok(());
        }
        let offers: Vec<_> = delegation_offers
            .iter()
            .map(|offered| offered.offer.clone())
            .collect();
        let storage = &self.state.storage;
        storage.offer_delegation_results(delegation_offers).await?;
        if let Some(program) = &self.unconfirmed_by {
            for offer in offers {
                storage
                    .confirm_program_steering(InputReceipt {
                        offer,
                        request: ReceivedBy::SentToProgram {
                            program: program.clone(),
                            after_call_position: None,
                        },
                    })
                    .await?;
            }
        }
        self.offered.store(true, Ordering::Release);
        Ok(())
    }
}

/// Holds a non-interactive turn (schedule run, workflow worker, or delegated
/// helper) open when its model stops calling tools while detached helpers it
/// launched are still running or have unclaimed results waiting.
pub(crate) struct PendingTurnHelpers {
    results: Arc<HelperResults>,
    /// Unclaimed result IDs that already triggered a follow-up round, so a
    /// provider or step that refuses to deliver them cannot cause an infinite loop.
    waited_results: Mutex<HashSet<Uuid>>,
}

impl PendingTurnHelpers {
    pub(crate) fn new(results: Arc<HelperResults>) -> Arc<Self> {
        Arc::new(Self {
            results,
            waited_results: Mutex::default(),
        })
    }
}

#[async_trait::async_trait]
impl PendingHelpers for PendingTurnHelpers {
    async fn wait_for_pending(
        &self,
        execution: &TurnExecutionContext,
        cancel: &CancellationToken,
    ) -> Result<bool, AgentError> {
        let waited_active = self
            .results
            .state
            .active_helpers
            .wait_for_turn_helpers(execution.turn_id, cancel)
            .await?;
        let mut waited_results = self.waited_results.lock().await;
        let mut has_new_unclaimed = false;
        for result in self.results.addressed_to(execution).await? {
            has_new_unclaimed |= waited_results.insert(result.id);
        }
        Ok(waited_active || has_new_unclaimed)
    }

    async fn waiting(&self, execution: &TurnExecutionContext) -> Result<Vec<Arrival>, AgentError> {
        let mut arrivals = Vec::new();
        for result in self.results.addressed_to(execution).await? {
            arrivals.push(self.results.arrival(execution, &result).await?);
        }
        Ok(arrivals)
    }
}

#[cfg(test)]
mod tests;
