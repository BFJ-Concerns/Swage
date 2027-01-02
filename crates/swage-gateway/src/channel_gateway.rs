//! External communication channel gateway and canonical delivery routing.
//!
//! Canonical model:
//! - `origin` identifies where an inbound message came from.
//! - `home_target` is an optional configured delivery target distinct from the
//!   origin; callers can use it to fan responses out to a default destination.
//! - `explicit_targets` are one-off additional destinations for a single run.
//! - `local_storage` records the final response in the gateway's delivery log.
//! - duplicate targets are removed before dispatch so overlapping rules do not
//!   emit the same user-facing delivery twice.
//!
//! The initial integrations are intentionally narrow dev adapters:
//! - `dev_dm` models direct-message routing keyed by `(account, user_id)`.
//! - `dev_thread` models thread-or-topic routing keyed by
//!   `(account, channel_id/thread_id)`.

use std::sync::LazyLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use swage_core::GatewayError;
use swage_storage::{
    NewDeliveryRecord, PendingChannelOrigin,
    model::{ChannelInboundMessage, NewSession},
};

use crate::state::AppState;
use crate::telegram::ChatQuestion;
use crate::thread_selection::resolve_thread_for_session;
use swage_storage::agent_questions::QuestionLink;

pub(crate) mod pending;
pub(crate) mod reply;
pub(crate) use pending::{OutstandingReplies, answer_batch};
use swage_storage::store::{ChatDelivery, ReplySource};

pub(crate) const WEBHOOK_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Webhook delivery is a frequent path, so retain its connection pool instead
/// of constructing a fresh client for every POST. A machine whose certificate
/// store cannot be read, as in a slim container, has no client, and each
/// delivery fails saying why.
static WEBHOOK_CLIENT: LazyLock<Result<reqwest::Client, String>> = LazyLock::new(|| {
    webhook_client(
        &swage_outbound_tls::PeerTrust::machine_store(),
        WEBHOOK_REQUEST_TIMEOUT,
    )
});

/// A client for webhooks at any address, verifying a peer as `trust` says
/// whichever scheme the address names: against the machine's certificate
/// store for the deliveries made.
fn webhook_client(
    trust: &swage_outbound_tls::PeerTrust,
    timeout: Duration,
) -> Result<reqwest::Client, String> {
    swage_outbound_tls::http_client_builder(trust)
        .map_err(|error| error.to_string())?
        .timeout(timeout)
        .redirect(delivery_redirects())
        .build()
        .map_err(|error| error.to_string())
}

// The delivery wire types live in the protocol crate (the schedule contract
// embeds them); re-exported here so gateway call sites keep their paths.
pub use swage_protocol::client::delivery::{
    DeliveryRoutingRequest, DeliveryTarget, ExternalChannelIntegration,
};
use swage_protocol::client::surface::{ModuleDelivery, WriteSurfaceModuleRequest};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChannelOrigin {
    pub integration: ExternalChannelIntegration,
    pub account: String,
    pub conversation: String,
}

impl ChannelOrigin {
    pub fn home_target(&self) -> DeliveryTarget {
        DeliveryTarget::Channel {
            integration: self.integration.clone(),
            account: self.account.clone(),
            conversation: self.conversation.clone(),
        }
    }
}

pub use swage_protocol::channel::{
    ChannelInboundResponse, ChannelStatusListResponse, ChannelStatusResponse, DeliveryLogQuery,
    DeliveryLogResponse, DevDmInboundRequest, DevThreadInboundRequest, RecordedDelivery,
};

pub async fn handle_dev_dm_inbound(
    state: &AppState,
    request: DevDmInboundRequest,
) -> Result<ChannelInboundResponse, GatewayError> {
    handle_inbound(
        state,
        ChannelOrigin {
            integration: ExternalChannelIntegration::DevDm,
            account: request.account,
            conversation: request.user_id,
        },
        request.text,
        request.routing,
    )
    .await
}

pub async fn handle_dev_thread_inbound(
    state: &AppState,
    request: DevThreadInboundRequest,
) -> Result<ChannelInboundResponse, GatewayError> {
    handle_inbound(
        state,
        ChannelOrigin {
            integration: ExternalChannelIntegration::DevThread,
            account: request.account,
            conversation: format!("{}/{}", request.channel_id, request.thread_id),
        },
        request.text,
        request.routing,
    )
    .await
}

pub async fn read_delivery_log(state: &AppState, query: DeliveryLogQuery) -> DeliveryLogResponse {
    DeliveryLogResponse {
        deliveries: state
            .storage
            .list_delivery_records_by_session(query.session_id)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|record| {
                let session_id = record.session_id?;
                parse_delivery_target(record.target).map(|target| RecordedDelivery {
                    session_id,
                    run_id: record.run_id,
                    turn_id: record.turn_id,
                    target,
                    content: record.content,
                    status: record.status,
                    delivered_at: record.delivered_at,
                })
            })
            .collect(),
    }
}

pub async fn list_channel_statuses(
    state: &AppState,
) -> Result<ChannelStatusListResponse, GatewayError> {
    let deliveries = state.storage.channel_delivery_summaries().await?;
    let routes = state.channel_routes.lock().await;
    let channels = [
        ExternalChannelIntegration::DevDm,
        ExternalChannelIntegration::DevThread,
        ExternalChannelIntegration::Telegram,
    ]
    .into_iter()
    .map(|integration| {
        let route_count = routes
            .keys()
            .filter(|origin| origin.integration == integration)
            .count();
        let summary = |status: &str| {
            deliveries.iter().find(|row| {
                row.integration == integration.as_metadata_value() && row.status == status
            })
        };
        let sent = summary("sent");
        let delivery_count = sent.map_or(0, |row| row.count);
        let last_delivery_at = sent.map(|row| row.latest);
        let telegram = state
            .telegram
            .as_ref()
            .filter(|_| integration == ExternalChannelIntegration::Telegram);
        let problem = telegram.and_then(|telegram| telegram.problem());
        let status = if problem.is_some() {
            "degraded"
        } else if telegram.is_some() {
            "polling"
        } else if route_count > 0 || delivery_count > 0 {
            "active"
        } else {
            "idle"
        };

        ChannelStatusResponse {
            integration: integration.as_metadata_value().to_string(),
            status: status.to_string(),
            route_count,
            delivery_count,
            last_delivery_at,
            uncertain_replies: summary("uncertain").map(|row| {
                swage_protocol::channel::UncertainReplies {
                    count: row.count,
                    latest_at: row.latest,
                    conversation: row.conversation.clone(),
                }
            }),
            problem,
        }
    })
    .collect();

    Ok(ChannelStatusListResponse { channels })
}

async fn handle_inbound(
    state: &AppState,
    origin: ChannelOrigin,
    text: String,
    routing: DeliveryRoutingRequest,
) -> Result<ChannelInboundResponse, GatewayError> {
    let session_id =
        ensure_session_for_origin(state, &origin, SessionResolutionPolicy::AllowDefaultTopic)
            .await?;
    if let Some(response) = answer_question(state, &origin, session_id, &text, None).await? {
        return Ok(ChannelInboundResponse {
            delivered_to: vec![origin.home_target()],
            response,
            ..empty_response(session_id)
        });
    }
    let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None).await?;
    let targets = resolve_delivery_targets(
        Some(&origin),
        DeliveryRoutingRequest {
            home_target: routing
                .home_target
                .clone()
                .or(configured_home_target(state, &origin).await?),
            ..routing.clone()
        },
    )?;
    // A busy session takes the message behind its turn; a session with
    // queued input, behind that input, as the store records no turn of the
    // message's own while messages wait.
    let found_holding = state.turn_ownership.session(session_id).holder().await;
    let chat = PendingChannelOrigin {
        integration: origin.integration.as_metadata_value().into(),
        account: origin.account.clone(),
        conversation: origin.conversation.clone(),
    };
    let reply_to = vec![ReplyDestination::Chat(ReplyChat {
        linked: linked_session_of(state, &chat).await? == Some(session_id),
        chat,
        routing,
    })];
    let result = if found_holding.is_some() {
        Err(GatewayError::TurnInProgress { session_id })
    } else {
        answer_message(state, session_id, text.clone(), &reply_to, &targets).await
    };
    match result {
        Ok(response) => Ok(response),
        Err(GatewayError::TurnInProgress { .. }) => {
            let queued = crate::turn_queue::queue_input_with_attribution(
                state,
                session_id,
                thread.id,
                crate::turn::TurnInput::text(&text),
                None,
                Some(swage_storage::QueuedTurnOptions::message_instead()),
                None,
                Vec::new(),
                crate::turn_queue::QueueAttendance::UnattendedUnlessBatched,
                reply_to,
                found_holding,
                crate::turn::Limits::NONE,
            )
            .await?;
            if let Some(holding) = found_holding {
                crate::question::waiting::let_go(state, session_id, holding).await?;
            }
            Ok(ChannelInboundResponse {
                queued: Some(queued),
                ..empty_response(session_id)
            })
        }
        Err(error) => Err(error),
    }
}

fn empty_response(session_id: Uuid) -> ChannelInboundResponse {
    ChannelInboundResponse {
        queued: None,
        session_id,
        delivered_to: Vec::new(),
        uncertain_to: Vec::new(),
        failed_to: Vec::new(),
        response: String::new(),
        answered: false,
    }
}

#[derive(Debug, Clone, Copy)]
enum SessionResolutionPolicy {
    AllowDefaultTopic,
    LinkedOnly,
}

/// The conversation a message from `origin` belongs to.
///
/// A linked chat's is the one its link names, whatever it reached before:
/// linking a chat again is how a person moves it to another topic or
/// agent. Where that conversation is gone, the chat goes on in the latest
/// it had in the link's own topic with the link's own agent, or in a new
/// one, and the link names it from then on. A chat with no link keeps the
/// conversation it reached last.
async fn ensure_session_for_origin(
    state: &AppState,
    origin: &ChannelOrigin,
    policy: SessionResolutionPolicy,
) -> Result<Uuid, GatewayError> {
    let integration = origin.integration.as_metadata_value();
    let link = state
        .storage
        .get_channel_link(integration, &origin.account, &origin.conversation)
        .await?;
    if let Some(link) = link {
        let session_id = linked_session(state, origin, link).await?;
        state
            .channel_routes
            .lock()
            .await
            .insert(origin.clone(), session_id);
        return Ok(session_id);
    }

    let routed = state.channel_routes.lock().await.get(origin).copied();
    if let Some(existing) = routed
        && state.storage.get_session(existing).await?.is_some()
    {
        return Ok(existing);
    }

    if let Some(existing) = state
        .storage
        .find_session_by_channel_origin(integration, &origin.account, &origin.conversation)
        .await?
    {
        state
            .channel_routes
            .lock()
            .await
            .insert(origin.clone(), existing.id);
        return Ok(existing.id);
    }

    if matches!(policy, SessionResolutionPolicy::LinkedOnly) {
        return Err(GatewayError::ValidationError(format!(
            "channel origin {}:{}:{} is not linked",
            origin.integration.as_metadata_value(),
            origin.account,
            origin.conversation
        )));
    }

    let topic = state.topic_store.general_scope().await?;
    let choice = crate::service::default_agent::choice(state, &topic).await?;
    let session_id = create_channel_session(state, origin, topic.id, &choice.effective).await?;

    state
        .channel_routes
        .lock()
        .await
        .insert(origin.clone(), session_id);

    Ok(session_id)
}

/// The conversation `link` joins `origin` to, found or opened, and named by
/// the link.
async fn linked_session(
    state: &AppState,
    origin: &ChannelOrigin,
    link: swage_storage::model::ChannelLink,
) -> Result<Uuid, GatewayError> {
    if let Some(named) = link.session_id
        && state.storage.get_session(named).await?.is_some()
    {
        return Ok(named);
    }
    let integration = origin.integration.as_metadata_value();
    let earlier = state
        .storage
        .find_session_by_channel_origin(integration, &origin.account, &origin.conversation)
        .await?
        .filter(|session| session.topic_id == link.topic_id && session.agent_id == link.agent_id);
    let session_id = match earlier {
        Some(session) => session.id,
        None => create_channel_session(state, origin, link.topic_id, &link.agent_id).await?,
    };
    if state
        .storage
        .bind_channel_session(&link, session_id)
        .await?
    {
        return Ok(session_id);
    }
    // Another message may already have opened the conversation. Never
    // write back a link the person changed or removed while we opened it.
    let current = state
        .storage
        .get_channel_link(integration, &origin.account, &origin.conversation)
        .await?
        .ok_or_else(|| GatewayError::ValidationError("This chat is no longer linked.".into()))?;
    current.session_id.ok_or_else(|| {
        GatewayError::RuntimeError(
            "The chat changed while its conversation was opening. Please try again.".into(),
        )
    })
}

/// Both channel opening routes establish the root thread before applying a
/// topic's default surfaces, including those of General.
async fn create_channel_session(
    state: &AppState,
    origin: &ChannelOrigin,
    topic_id: Uuid,
    agent_id: &str,
) -> Result<Uuid, GatewayError> {
    let session = state
        .storage
        .create_session(NewSession {
            topic_id,
            agent_id: agent_id.to_string(),
            origin: swage_storage::SessionOrigin::Direct,
            metadata: Some(serde_json::json!({
                "channel_origin": {
                    "integration": origin.integration,
                    "account": origin.account,
                    "conversation": origin.conversation
                }
            })),
            active_workspace_attachment_id: None,
        })
        .await?;
    state
        .storage
        .create(swage_storage::model::NewThread {
            session_id: session.id,
            agent_id: agent_id.to_string(),
        })
        .await?;
    crate::surface::open_default_surfaces(state.storage.as_ref(), &state.broadcast, session.id)
        .await?;
    Ok(session.id)
}

async fn configured_home_target(
    state: &AppState,
    origin: &ChannelOrigin,
) -> Result<Option<DeliveryTarget>, GatewayError> {
    state
        .storage
        .get_channel_link(
            origin.integration.as_metadata_value(),
            &origin.account,
            &origin.conversation,
        )
        .await?
        .map_or(Ok(None), home_of)
}

fn home_of(
    link: swage_storage::model::ChannelLink,
) -> Result<Option<DeliveryTarget>, GatewayError> {
    link.home_target
        .map(serde_json::from_value::<DeliveryTarget>)
        .transpose()
        .map_err(|error| {
            GatewayError::ValidationError(format!(
                "invalid stored channel home_target for {}:{}:{}: {error}",
                link.integration, link.account, link.conversation
            ))
        })
}

pub async fn drain_channel_queue(state: AppState) {
    if let Err(error) = drain_channel_queue_checked(&state).await {
        tracing::warn!("failed to drain channel queue origin: {error}");
    }
}

pub async fn drain_channel_queue_checked(state: &AppState) -> Result<(), GatewayError> {
    // One at a time: a message that two drains read could answer two
    // questions, or answer one and go to the agent as well.
    let _drain = state.channel_drains.lock().await;
    // Finish acknowledged link commands before draining inbound messages so a
    // message arriving right behind `/link` in the same batch sees the link.
    (Box::pin(crate::telegram::drain_pending_link_commands(state))
        as futures::future::BoxFuture<'_, ()>)
        .await;
    if let Err(error) = pending::tell_discarded(state).await {
        tracing::warn!(%error, "could not notify a chat about a deleted message");
    }
    drain_channel_queue_resolving(state, |state, row| {
        Box::pin(resolve_channel_destination(state, row))
    })
    .await
}

async fn drain_channel_queue_resolving(
    state: &AppState,
    resolve: impl for<'a> Fn(
        &'a AppState,
        &'a ChannelInboundMessage,
    ) -> futures::future::BoxFuture<
        'a,
        Result<Option<(Uuid, Uuid)>, GatewayError>,
    > + Send
    + Sync,
) -> Result<(), GatewayError> {
    let rows = state.storage.list_pending_channel_messages().await?;
    // Transfer inbox arrivals to the shared queue in the order read from
    // the inbox, including arrivals from chats linked to the same session.
    let mut batches: Vec<(Uuid, Uuid, Vec<ChannelInboundMessage>)> = Vec::new();
    let mut first_error = None;
    for row in rows {
        match resolve(state, &row).await {
            Ok(Some((session_id, thread_id))) => {
                if let Some((_, _, batch)) = batches.iter_mut().find(|(id, _, _)| *id == session_id)
                {
                    batch.push(row);
                } else {
                    batches.push((session_id, thread_id, vec![row]));
                }
            }
            Ok(None) => {}
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }
    for (session_id, thread_id, rows) in batches {
        if let Err(error) = queue_channel_rows(state, session_id, thread_id, rows).await
            && first_error.is_none()
        {
            first_error = Some(error);
        }
    }
    if let Some(error) = first_error {
        Err(error)
    } else {
        Ok(())
    }
}

/// The chat `link` joins to Swage.
pub(crate) fn origin_of_link(
    link: &swage_storage::model::ChannelLink,
) -> Result<ChannelOrigin, GatewayError> {
    channel_origin(&PendingChannelOrigin {
        integration: link.integration.clone(),
        account: link.account.clone(),
        conversation: link.conversation.clone(),
    })
}

/// Take a message from `origin` as the person's answer to a question put in
/// that chat, and say in the chat how it was taken. `None` is a message for
/// the agent.
///
/// `kept` is the message's place in the inbox. It stays in the inbox until the
/// answer is recorded (or rejected as too late / not offered), so a transient
/// failure while taking the answer does not drop the person's reply.
async fn answer_question(
    state: &AppState,
    origin: &ChannelOrigin,
    session_id: Uuid,
    text: &str,
    kept: Option<&ChannelInboundMessage>,
) -> Result<Option<String>, GatewayError> {
    let kept_id = kept.map(|row| row.id);
    let mut taken = if let Some(result) =
        crate::agent_questions::chats::answer(state, origin, text, kept).await?
    {
        result
    } else {
        let Some(answer) = crate::question::chats::answer_with_origin_meta(
            state,
            origin,
            session_id,
            text,
            kept.map_or_else(chrono::Utc::now, |row| row.received_at),
            kept.and_then(|row| row.sent_at),
            kept.and_then(|row| row.external_message_id),
            kept.and_then(|row| row.reply_to_message_id),
        )
        .await?
        else {
            return Ok(None);
        };
        answer.give_discarding(state, kept_id).await?
    };
    // For notices or refusals that wrote no approval row, discard the inbox
    // message now (an approval commit already discarded it atomically in the
    // same transaction, making this a clean no-op).
    if let Some(message_id) = kept_id
        && let Err(error) = state
            .storage
            .discard_channel_messages(vec![message_id], "answered_question")
            .await
    {
        tracing::warn!(%session_id, %message_id, %error, "answer was recorded, but its inbox message could not be discarded");
    }
    // Direct inbound callers receive this text too, even if delivery fails.
    state.storage.registered_secret_values().mask(&mut taken);
    // The answer stands whether or not the chat hears that it does.
    if let Err(error) = deliver_to_targets(
        state,
        session_id,
        DeliveryAttribution::default(),
        &[origin.home_target()],
        &taken,
    )
    .await
    {
        tracing::warn!(%session_id, %error, "a chat could not be told how its answer was taken");
    }
    Ok(Some(taken))
}

pub(crate) fn channel_origin(
    pending: &PendingChannelOrigin,
) -> Result<ChannelOrigin, GatewayError> {
    let integration = pending
        .integration
        .parse::<ExternalChannelIntegration>()
        .map_err(GatewayError::ValidationError)?;
    Ok(ChannelOrigin {
        integration,
        account: pending.account.clone(),
        conversation: pending.conversation.clone(),
    })
}

async fn resolve_channel_destination(
    state: &AppState,
    row: &ChannelInboundMessage,
) -> Result<Option<(Uuid, Uuid)>, GatewayError> {
    let origin = channel_origin(&PendingChannelOrigin {
        integration: row.integration.clone(),
        account: row.account.clone(),
        conversation: row.conversation.clone(),
    })?;
    let session_id = match ensure_session_for_origin(
        state,
        &origin,
        SessionResolutionPolicy::LinkedOnly,
    )
    .await
    {
        Ok(session_id) => session_id,
        Err(GatewayError::ValidationError(_))
            if origin.integration == ExternalChannelIntegration::Telegram =>
        {
            state
                .storage
                .discard_channel_messages(vec![row.id], "unlinked")
                .await?;
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if answer_question(state, &origin, session_id, &row.content, Some(row))
        .await?
        .is_some()
    {
        return Ok(None);
    }
    let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None).await?;
    Ok(Some((session_id, thread.id)))
}

async fn queue_channel_rows(
    state: &AppState,
    session_id: Uuid,
    thread_id: Uuid,
    rows: Vec<ChannelInboundMessage>,
) -> Result<(), GatewayError> {
    let inputs = rows
        .iter()
        .map(|row| swage_storage::NewQueuedTurnInput {
            own_turn: false,
            requested_model: None,
            turn_options: Some(swage_storage::QueuedTurnOptions::message_instead()),
            skill_names: Vec::new(),
            delivery_targets: Vec::new(),
            attended: false,
            client_id: None,
            session_id,
            thread_id,
            origin: swage_storage::MessageOrigin::User,
            content: row.content.clone(),
            attachments: Vec::new(),
            schedule_run_id: None,
            channel_message_ids: vec![row.id],
            limits_handed_on: None,
        })
        .collect();
    let found_holding = state.turn_ownership.session(session_id).holder().await;
    match crate::turn_queue::queue_arrival(
        state,
        session_id,
        found_holding,
        state.storage.enqueue_turn_inputs(inputs),
    )
    .await
    {
        Ok(_) => {}
        Err(error @ GatewayError::Storage(swage_core::StorageError::ConstraintViolation(_))) => {
            let queued = state.storage.list_queued_turn_inputs(session_id).await?;
            if !rows.iter().all(|row| {
                queued
                    .iter()
                    .any(|input| input.channel_message_ids.contains(&row.id))
            }) {
                return Err(error);
            }
        }
        Err(error) => return Err(error),
    }
    // A turn that waits for an answer goes on, now that they said something
    // else — releasing only the exact turn that held the session when this
    // message was queued.
    if let Some(holding) = found_holding {
        crate::question::waiting::let_go(state, session_id, holding).await?;
    }
    Ok(())
}

/// Where the reply to a message goes, as kept with the message.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum ReplyDestination {
    Named(DeliveryTarget),
    /// The chat the message came from, whose link says where a reply goes at
    /// the time it is sent.
    Chat(ReplyChat),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ReplyChat {
    pub chat: PendingChannelOrigin,
    /// Whether the chat was linked to the conversation as it wrote. One that
    /// was hears no more once the person has unlinked it.
    pub linked: bool,
    pub routing: DeliveryRoutingRequest,
}

impl ReplyDestination {
    /// The chat of a message that reached the conversation through its link.
    pub(crate) fn linked(chat: PendingChannelOrigin) -> Self {
        Self::Chat(ReplyChat {
            chat,
            linked: true,
            routing: DeliveryRoutingRequest::default(),
        })
    }
}

pub(crate) fn stored_destinations(
    destinations: &[ReplyDestination],
) -> Result<Vec<serde_json::Value>, GatewayError> {
    destinations
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<_, _>>()
        .map_err(|error| GatewayError::ValidationError(error.to_string()))
}

async fn linked_session_of(
    state: &AppState,
    chat: &PendingChannelOrigin,
) -> Result<Option<Uuid>, GatewayError> {
    Ok(state
        .storage
        .get_channel_link(&chat.integration, &chat.account, &chat.conversation)
        .await?
        .and_then(|link| link.session_id))
}

pub(crate) async fn still_linked(
    state: &AppState,
    link: &QuestionLink,
) -> Result<bool, GatewayError> {
    Ok(current_question_link(state, link).await?.is_some())
}

async fn current_question_link(
    state: &AppState,
    link: &QuestionLink,
) -> Result<Option<swage_storage::model::ChannelLink>, GatewayError> {
    let chat = &link.chat;
    let Some(live) = state
        .storage
        .get_channel_link(&chat.integration, &chat.account, &chat.conversation)
        .await?
    else {
        return Ok(None);
    };
    Ok(link.matches(&live).then_some(live))
}

/// Whether the two name one place. A schedule or a home address written by
/// hand can name the bot in any way its writer liked, and a name Swage hasn't
/// met reaches the chat through the bot it has.
pub(crate) async fn same_address(
    state: &AppState,
    one: &DeliveryTarget,
    other: &DeliveryTarget,
) -> Result<bool, GatewayError> {
    if one == other {
        return Ok(true);
    }
    let (
        DeliveryTarget::Channel {
            integration: ExternalChannelIntegration::Telegram,
            account: one_bot,
            conversation: one_chat,
        },
        DeliveryTarget::Channel {
            integration: ExternalChannelIntegration::Telegram,
            account: other_bot,
            conversation: other_chat,
        },
    ) = (one, other)
    else {
        return Ok(false);
    };
    if one_chat != other_chat {
        return Ok(false);
    }
    let Some(telegram) = &state.telegram else {
        return Ok(false);
    };
    let known = (
        names_a_known_bot(state, one_bot).await?,
        names_a_known_bot(state, other_bot).await?,
    );
    Ok(match known {
        (true, true) => false,
        (false, false) => true,
        (true, false) => *one_bot == telegram.own_id().await?,
        (false, true) => *other_bot == telegram.own_id().await?,
    })
}

/// Whether any of `targets` names the same place as `target`.
pub(crate) async fn includes_address(
    state: &AppState,
    targets: &[DeliveryTarget],
    target: &DeliveryTarget,
) -> Result<bool, GatewayError> {
    if targets.contains(target) {
        return Ok(true);
    }
    for named in targets {
        if same_address(state, named, target).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A prepared copy addressed through the link's home must still have
/// that home when the gateway sends it, including after a restart.
async fn link_allows(
    state: &AppState,
    link: &QuestionLink,
    target: &DeliveryTarget,
) -> Result<bool, GatewayError> {
    let Some(live) = current_question_link(state, link).await? else {
        return Ok(false);
    };
    let mut addresses = vec![channel_origin(&link.chat)?.home_target()];
    addresses.extend(home_of(live)?);
    includes_address(state, &addresses, target).await
}

/// Where the reply to a queued input goes.
#[derive(Debug, Default)]
pub(crate) struct ReplyTargets {
    /// What is sent whatever came of the turn.
    pub(crate) replied: Vec<DeliveryTarget>,
    /// Keep these checks with prepared deliveries through shutdown.
    pub(crate) required_links: Vec<(DeliveryTarget, QuestionLink)>,
    /// Where the schedules behind the input send their output, which only a
    /// written reply is. Paired with the schedule id so mid-send or
    /// across-restart withdrawals are checked before sending.
    pub(crate) output: Vec<(Uuid, DeliveryTarget)>,
    /// Those of `output` whose chat answered the question behind the input.
    /// It hears how the work ended, a written reply or not.
    pub(crate) answered_from: Vec<DeliveryTarget>,
    /// Explanations of authorised schedule outputs held back (withdrawn or
    /// predating routing snapshots) so the conversation sees them.
    pub(crate) withheld_output: Vec<String>,
    pub(crate) unresolved: bool,
}

impl ReplyTargets {
    /// Take on where `other` sends what comes of the same turn.
    pub(crate) fn merge(&mut self, other: Self) {
        self.unresolved |= other.unresolved;
        for (target, link) in other.required_links {
            // One named for its own sake hangs on no link.
            let named = self.replied.contains(&target)
                && !self.required_links.iter().any(|(own, _)| *own == target);
            if !named {
                self.required_links.push((target, link));
            }
        }
        for target in other.replied {
            push_unique_target(&mut self.replied, target);
        }
        for target in other.answered_from {
            push_unique_target(&mut self.answered_from, target);
        }
        for (schedule, target) in other.output {
            if !self.output.iter().any(|(_, existing)| existing == &target) {
                self.output.push((schedule, target));
            }
        }
        for reason in other.withheld_output {
            if !self.withheld_output.contains(&reason) {
                self.withheld_output.push(reason);
            }
        }
    }

    fn add_reply(&mut self, target: DeliveryTarget, link: Option<&QuestionLink>) {
        // A separately named copy survives withdrawal of a configured
        // home. Otherwise keep every link that can still authorise it.
        let seen = self.replied.contains(&target);
        if !seen {
            self.replied.push(target.clone());
        }
        let Some(link) = link else {
            self.required_links
                .retain(|(address, _)| *address != target);
            return;
        };
        if !seen
            || self
                .required_links
                .iter()
                .any(|(address, _)| *address == target)
        {
            let route = (target, link.clone());
            if !self.required_links.contains(&route) {
                self.required_links.push(route);
            }
        }
    }
}

/// Those of `required` that authorise a copy for `target`. One named for its
/// own sake needs none.
fn links_to(
    required: &[(DeliveryTarget, QuestionLink)],
    target: &DeliveryTarget,
) -> Vec<QuestionLink> {
    required
        .iter()
        .filter(|(address, _)| address == target)
        .map(|(_, link)| link.clone())
        .collect()
}

/// Whether `input` goes on with work begun earlier, so that where its reply
/// goes is asked again as it is sent.
pub(crate) fn goes_on(input: &swage_storage::turn_input_account::QueuedInputSource) -> bool {
    matches!(
        input.origin,
        swage_storage::MessageOrigin::Platform | swage_storage::MessageOrigin::Delegation
    ) || input
        .queue
        .as_ref()
        .and_then(|queue| queue.turn_options.as_ref())
        .is_some_and(|options| options.continues_work())
}

/// Where the reply to `input`, answered by a turn of `conversation`, goes now.
///
/// The reply to a message itself goes to its chat whatever has become of the
/// link. Work that went on after a wait or a restart asks again: a chat
/// unlinked since, or linked to another conversation, is sent nothing.
pub(crate) async fn reply_targets(
    state: &AppState,
    conversation: Uuid,
    input: swage_storage::turn_input_account::QueuedInputSource,
) -> Result<ReplyTargets, GatewayError> {
    let goes_on = goes_on(&input);
    let options = input
        .queue
        .and_then(|queue| queue.turn_options)
        .unwrap_or_default();
    targets_of(
        state,
        conversation,
        input.delivery_targets,
        &input.channel_message_ids,
        goes_on,
        options,
    )
    .await
}

/// Where the chats hear what came of `turn` whose answers it took up as it
/// worked, rather than as the message that started it.
pub(crate) async fn answering_chats(
    state: &AppState,
    conversation: Uuid,
    turn: &swage_storage::Turn,
) -> Result<ReplyTargets, GatewayError> {
    let mut targets = ReplyTargets::default();
    for question in state
        .storage
        .agent_questions(swage_storage::agent_questions::Scope::Turn(turn.id))
        .await?
    {
        let (Some(chat), true) = (question.answered_from, question.heard_in == Some(turn.id))
        else {
            continue;
        };
        let options = swage_storage::QueuedTurnOptions {
            question_links: Some(question.route.links),
            answered_from: vec![chat],
            resume_schedules: question
                .route
                .schedules
                .iter()
                .map(|run| run.schedule_id)
                .collect(),
            resume_schedule_routing: question.route.schedules,
            ..Default::default()
        };
        let heard = targets_of(state, conversation, Vec::new(), &[], false, options).await?;
        targets.merge(heard);
    }
    Ok(targets)
}

/// Where what came of work goes, by the chats and schedules behind it.
async fn targets_of(
    state: &AppState,
    conversation: Uuid,
    mut stored: Vec<serde_json::Value>,
    messages: &[Uuid],
    goes_on: bool,
    options: swage_storage::QueuedTurnOptions,
) -> Result<ReplyTargets, GatewayError> {
    let swage_storage::QueuedTurnOptions {
        resume_schedules: schedules,
        resume_schedule_routing: schedule_routing,
        question_links,
        answered_from,
        ..
    } = options;
    if schedules.is_empty() {
        let answered: Vec<_> = answered_from
            .iter()
            .cloned()
            .map(ReplyDestination::linked)
            .collect();
        stored.extend(stored_destinations(&answered)?);
    }
    let mut targets = resolve_chats(
        state,
        conversation,
        stored,
        messages,
        goes_on,
        question_links.as_deref(),
    )
    .await?;
    for schedule in schedules {
        let live = match crate::schedule::output_targets(state, schedule).await {
            Ok(output) => output,
            Err(error) => {
                tracing::warn!(%schedule, %error, "could not read a schedule's reply destinations");
                targets.unresolved = true;
                continue;
            }
        };
        let snapshots: Vec<&serde_json::Value> = schedule_routing
            .iter()
            .filter(|entry| entry.schedule_id == schedule)
            .filter_map(|entry| entry.delivery_routing.as_ref())
            .collect();
        if snapshots.is_empty() {
            let note = "This resumed schedule run began before Swage recorded its authorised destinations, so its answer was not sent automatically.".to_owned();
            if !targets.withheld_output.contains(&note) {
                targets.withheld_output.push(note);
            }
            continue;
        }
        let mut authorised = Vec::new();
        for routing in snapshots {
            match crate::schedule::routing_targets(routing) {
                Ok(parsed) => {
                    for target in parsed {
                        push_unique_target(&mut authorised, target);
                    }
                }
                Err(error) => {
                    tracing::warn!(%schedule, %error, "could not read a schedule's snapshotted reply destinations");
                    targets.unresolved = true;
                }
            }
        }
        let mut any_withdrawn = false;
        for target in authorised {
            if includes_address(state, &live, &target).await? {
                if !targets
                    .output
                    .iter()
                    .any(|(_, existing)| existing == &target)
                {
                    targets.output.push((schedule, target));
                }
            } else {
                any_withdrawn = true;
            }
        }
        if any_withdrawn {
            let note = "A destination was removed from the schedule before this resumed run finished, so its copy was not sent automatically.".to_owned();
            if !targets.withheld_output.contains(&note) {
                targets.withheld_output.push(note);
            }
        }
    }
    // The schedule itself authorises reports to addresses with no chat
    // link. Where a link carried the question it must still be the same one.
    for link in question_links.unwrap_or_default() {
        let chat = channel_origin(&link.chat)?.home_target();
        let mut reports = Vec::new();
        for (_, target) in &targets.output {
            if same_address(state, target, &chat).await? {
                reports.push(target.clone());
            }
        }
        if reports.is_empty() {
            continue;
        }
        if still_linked(state, &link).await? {
            if answered_from.contains(&link.chat) {
                targets.answered_from.extend(reports.iter().cloned());
            }
            for target in reports {
                targets.required_links.push((target, link.clone()));
            }
        } else {
            targets
                .output
                .retain(|(_, target)| !reports.contains(target));
            let note = "A reporting chat’s link changed before this resumed run finished, so its copy was not sent automatically.".to_owned();
            if !targets.withheld_output.contains(&note) {
                targets.withheld_output.push(note);
            }
        }
    }
    Ok(targets)
}

async fn resolve_chats(
    state: &AppState,
    conversation: Uuid,
    stored: Vec<serde_json::Value>,
    messages: &[Uuid],
    goes_on: bool,
    question_links: Option<&[QuestionLink]>,
) -> Result<ReplyTargets, GatewayError> {
    let mut unresolved = false;
    let mut destinations = Vec::new();
    for value in stored {
        match serde_json::from_value::<ReplyDestination>(value) {
            Ok(destination) => destinations.push(destination),
            Err(_) => unresolved = true,
        }
    }
    let rows = state.storage.channel_messages(messages).await?;
    unresolved |= rows.len() < messages.len();
    destinations.extend(origins(rows).into_iter().map(ReplyDestination::linked));
    let mut targets = ReplyTargets::default();
    for destination in destinations {
        let ReplyChat {
            chat,
            linked,
            routing,
        } = match destination {
            ReplyDestination::Named(target) => {
                targets.add_reply(target, None);
                continue;
            }
            ReplyDestination::Chat(chat) => chat,
        };
        let Ok(origin) = channel_origin(&chat) else {
            unresolved = true;
            continue;
        };
        let link = question_links.and_then(|links| links.iter().find(|link| link.chat == chat));
        let live = match link {
            Some(original) => current_question_link(state, original).await?,
            // A replacement link cannot inherit an earlier question.
            None if linked && question_links.is_some() => None,
            None => {
                state
                    .storage
                    .get_channel_link(&chat.integration, &chat.account, &chat.conversation)
                    .await?
            }
        };
        let hears = if goes_on {
            match live.as_ref().and_then(|current| current.session_id) {
                Some(session) => session == conversation,
                None => !linked && link.is_none(),
            }
        } else {
            // The chat wrote the message itself, unless it answered a
            // question: that goes by the link the question was put through.
            question_links.is_none() || live.is_some() || !linked
        };
        let own = origin.home_target();
        let mut configured = None;
        let resolved = if hears {
            let home_target = match routing.home_target.clone() {
                Some(named) => Some(named),
                None => {
                    let home = live.map_or(Ok(None), home_of).unwrap_or_else(|_| {
                        unresolved = true;
                        None
                    });
                    configured = home
                        .clone()
                        .filter(|target| !routing.explicit_targets.contains(target));
                    home
                }
            };
            match resolve_delivery_targets(
                Some(&origin),
                DeliveryRoutingRequest {
                    home_target,
                    ..routing
                },
            ) {
                Ok(targets) => targets,
                Err(_) => {
                    unresolved = true;
                    continue;
                }
            }
        } else {
            // What the message named besides its own chat does not hang on
            // that chat's link.
            routing
                .home_target
                .into_iter()
                .chain(routing.explicit_targets)
                .filter(|target| *target != own)
                .chain(
                    routing
                        .store_local_output
                        .then_some(DeliveryTarget::LocalStorage),
                )
                .collect()
        };
        for target in resolved {
            let required = link.filter(|_| target == own || configured.as_ref() == Some(&target));
            targets.add_reply(target, required);
        }
    }
    targets.unresolved = unresolved;
    Ok(targets)
}

/// The chats that sent `messages`, whichever turn answers them: a restart hands
/// them on to the turn that carries the work on.
pub(crate) async fn chats_answered(
    state: &AppState,
    messages: &[Uuid],
) -> Result<Vec<PendingChannelOrigin>, GatewayError> {
    Ok(origins(state.storage.channel_messages(messages).await?))
}

fn origins(rows: Vec<ChannelInboundMessage>) -> Vec<PendingChannelOrigin> {
    let mut chats = Vec::new();
    for row in rows {
        let chat = PendingChannelOrigin {
            integration: row.integration,
            account: row.account,
            conversation: row.conversation,
        };
        if !chats.contains(&chat) {
            chats.push(chat);
        }
    }
    chats
}

/// Run a chat's message as a turn of its own and send `targets` what came
/// of that turn. An empty response awaits the answer from the turn that
/// carries the work on after a restart.
async fn answer_message(
    state: &AppState,
    session_id: Uuid,
    text: String,
    reply_to: &[ReplyDestination],
    targets: &[DeliveryTarget],
) -> Result<ChannelInboundResponse, GatewayError> {
    let _sending = state.sends.token();
    let ended = run_channel_turn(state, session_id, text, reply_to).await?;
    let reply = match &ended {
        Some(turn) => reply::Reply::of(state, turn).await,
        None => Some(reply::Reply::conversation_deleted()),
    };
    let mut response = empty_response(session_id);
    if let Some(reply) = reply {
        let deliveries = if let Some(turn) = &ended {
            let mut planned: Vec<_> =
                pending::for_targets(Some((session_id, turn.id)), targets, &reply.text)
                    .into_iter()
                    .map(|row| (row, reply.shutdown_notice))
                    .collect();
            let answering = answering_chats(state, session_id, turn).await?;
            for row in pending::rows_for(state, session_id, turn, &reply, answering).await {
                if !row
                    .0
                    .target
                    .as_ref()
                    .is_some_and(|own| targets.contains(own))
                {
                    planned.push(row);
                }
            }
            pending::prepare_and_send(state, ReplySource::Turn(turn.id), planned).await?
        } else {
            send_to_targets(
                state,
                None,
                DeliveryAttribution::default(),
                targets,
                &reply.text,
                None,
            )
            .await
        };
        // A failure response invites a retry of the whole request. Where
        // any destination may have the reply, report each outcome instead.
        let partial = deliveries.any_sent && !deliveries.failed.is_empty();
        if !partial
            && deliveries.uncertain.is_empty()
            && let Some(error) = deliveries.error
        {
            return Err(error);
        }
        response.delivered_to = deliveries.delivered;
        response.uncertain_to = deliveries.uncertain;
        response.failed_to = deliveries.failed;
        response.response = reply.text;
        response.answered = reply.answered;
    } else if let Some(turn) = ended {
        state
            .storage
            .prepare_chat_deliveries(ReplySource::Turn(turn.id), &[])
            .await?;
    }
    Ok(response)
}

/// Run the message and return its turn as it ended: `None` where the
/// conversation was deleted meanwhile.
async fn run_channel_turn(
    state: &AppState,
    session_id: Uuid,
    text: String,
    reply_to: &[ReplyDestination],
) -> Result<Option<swage_storage::Turn>, GatewayError> {
    let input = crate::turn::TurnInput::text(&text);
    let (turn, mut owner) = crate::turn::claim_message_turn(
        state,
        session_id,
        None,
        &input,
        swage_storage::model::TurnAttribution {
            delivery_targets: stored_destinations(reply_to)?,
            ..Default::default()
        },
    )
    .await
    .map_err(|refusal| refusal.into_error(session_id))?;
    let settlement = owner.observe_settlement();
    let result = Box::pin(crate::turn::process_turn_with_existing_turn(
        state,
        session_id,
        Some(turn.thread_id),
        input,
        None,
        None,
        None,
        None,
        crate::turn::TurnAuthority::Owned(owner),
        crate::turn::TurnAttendance::Unattended,
    ))
    .await;
    match settlement.await {
        Ok(ended) => Ok(ended),
        Err(_) => {
            result?;
            Err(GatewayError::RuntimeError(format!(
                "channel turn {} lost its owner before settlement",
                turn.id
            )))
        }
    }
}

pub fn resolve_delivery_targets(
    origin: Option<&ChannelOrigin>,
    routing: DeliveryRoutingRequest,
) -> Result<Vec<DeliveryTarget>, GatewayError> {
    let targets = targets_named_by(origin, routing)?;
    if targets.is_empty() {
        return Err(GatewayError::ValidationError(
            "delivery routing resolved no targets".into(),
        ));
    }
    Ok(targets)
}

/// The destinations `routing` names, which can be none.
pub(crate) fn targets_named_by(
    origin: Option<&ChannelOrigin>,
    routing: DeliveryRoutingRequest,
) -> Result<Vec<DeliveryTarget>, GatewayError> {
    let mut targets = Vec::new();

    if routing.deliver_to_origin {
        let origin = origin.ok_or_else(|| {
            GatewayError::ValidationError(
                "delivery routing requested origin delivery without an origin".into(),
            )
        })?;
        push_unique_target(&mut targets, origin.home_target());
    }

    if let Some(home_target) = routing.home_target {
        push_unique_target(&mut targets, home_target);
    }

    for target in routing.explicit_targets {
        push_unique_target(&mut targets, target);
    }

    if routing.store_local_output {
        push_unique_target(&mut targets, DeliveryTarget::LocalStorage);
    }

    Ok(targets)
}

pub(crate) fn push_unique_target(targets: &mut Vec<DeliveryTarget>, target: DeliveryTarget) {
    if !targets.contains(&target) {
        targets.push(target);
    }
}

/// Send `content` to each target and record each attempt. `session_id` is
/// the conversation the output came from: none where a schedule's script
/// wrote it and the schedule continues no conversation.
pub async fn deliver_to_targets(
    state: &AppState,
    session_id: impl Into<Option<Uuid>>,
    attribution: DeliveryAttribution,
    targets: &[DeliveryTarget],
    content: &str,
) -> Result<(), GatewayError> {
    send_to_targets(
        state,
        session_id.into(),
        attribution,
        targets,
        content,
        None,
    )
    .await
    .error
    .map_or(Ok(()), Err)
}

/// Result of sending a question card to one linked chat.
pub(crate) enum QuestionChatDelivery {
    Delivered { external_message_ids: Vec<i64> },
    Uncertain,
    Failed(GatewayError),
}

/// Deliver a question to one linked chat target, distinguishing confirmed
/// delivery (with the external message IDs of all its parts where available)
/// from uncertain outcomes (timeouts, redirects, partial chunk failures) and
/// clean failures.
pub(crate) async fn deliver_question_to_chat(
    state: &AppState,
    session_id: Uuid,
    attribution: DeliveryAttribution,
    target: &DeliveryTarget,
    content: &str,
    question: Option<ChatQuestion<'_>>,
) -> QuestionChatDelivery {
    let deliveries = send_to_targets(
        state,
        Some(session_id),
        attribution,
        std::slice::from_ref(target),
        content,
        question,
    )
    .await;
    if !deliveries.uncertain.is_empty() {
        return QuestionChatDelivery::Uncertain;
    }
    if !deliveries.delivered.is_empty() {
        return QuestionChatDelivery::Delivered {
            external_message_ids: deliveries.external_message_ids,
        };
    }
    QuestionChatDelivery::Failed(
        deliveries
            .error
            .unwrap_or_else(|| GatewayError::RuntimeError("chat delivery failed".into())),
    )
}

#[derive(Default)]
struct Deliveries {
    // The public list also includes development routes that take no
    // messages. Those alone cannot turn a refusal into a partial success.
    any_sent: bool,
    delivered: Vec<DeliveryTarget>,
    uncertain: Vec<DeliveryTarget>,
    failed: Vec<DeliveryTarget>,
    external_message_ids: Vec<i64>,
    error: Option<GatewayError>,
}

async fn send_to_targets(
    state: &AppState,
    session_id: Option<Uuid>,
    attribution: DeliveryAttribution,
    targets: &[DeliveryTarget],
    content: &str,
    question: Option<ChatQuestion<'_>>,
) -> Deliveries {
    send_attempts(
        state,
        targets
            .iter()
            .map(|target| Attempt {
                session_id,
                attribution,
                target,
                content,
                question,
                pending: None,
                allow_during_shutdown: false,
            })
            .collect(),
    )
    .await
}

struct Attempt<'a> {
    session_id: Option<Uuid>,
    attribution: DeliveryAttribution,
    target: &'a DeliveryTarget,
    content: &'a str,
    question: Option<ChatQuestion<'a>>,
    pending: Option<&'a ChatDelivery>,
    allow_during_shutdown: bool,
}

const WITHDRAWN_SCHEDULE_DESTINATION_REASON: &str =
    "This destination was removed from the schedule before this run finished.";

/// How long to go on asking whether a destination may still be sent to.
const LOOKUP_LIMIT: Duration = Duration::from_secs(30);

/// Ask whether a destination may still be sent to until the store or the bot
/// says. Not being able to look it up takes nothing from the destination, so
/// an error here leaves what it was to be sent for later.
async fn looked_up<F: Future<Output = Result<bool, GatewayError>>>(
    state: &AppState,
    ask: impl Fn() -> F,
) -> Result<bool, GatewayError> {
    let until = tokio::time::Instant::now() + LOOKUP_LIMIT;
    let mut delay = Duration::from_millis(100);
    loop {
        match ask().await {
            Ok(known) => return Ok(known),
            Err(error)
                if tokio::time::Instant::now() + delay > until
                    || state
                        .turn_shutdown_started
                        .load(std::sync::atomic::Ordering::Acquire) =>
            {
                tracing::warn!(%error, "could not check a destination, so nothing was sent to it yet");
                return Err(error);
            }
            Err(error) => {
                tracing::debug!(%error, "checking a destination again");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(5));
            }
        }
    }
}

async fn schedule_target_still_configured(
    state: &AppState,
    schedule_id: Uuid,
    target: &DeliveryTarget,
) -> Result<bool, GatewayError> {
    looked_up(state, async || {
        let live = crate::schedule::output_targets(state, schedule_id).await?;
        includes_address(state, &live, target).await
    })
    .await
}

async fn still_entitled(
    state: &AppState,
    item: &ChatDelivery,
    target: &DeliveryTarget,
) -> Result<bool, GatewayError> {
    if let Some(id) = item.schedule_id
        && !schedule_target_still_configured(state, id, target).await?
    {
        return Ok(false);
    }
    looked_up(state, async || {
        for link in &item.required_links {
            if link_allows(state, link, target).await? {
                return Ok(true);
            }
        }
        Ok(item.required_links.is_empty())
    })
    .await
}

async fn send_attempts(state: &AppState, attempts: Vec<Attempt<'_>>) -> Deliveries {
    let mut deliveries = Deliveries::default();
    let mut recording_failure = None;
    for Attempt {
        session_id,
        attribution,
        target,
        content,
        question,
        pending,
        allow_during_shutdown,
    } in attempts
    {
        let stop_on_shutdown = !allow_during_shutdown;
        if stop_on_shutdown
            && pending.is_none_or(|item| !item.sending)
            && state
                .turn_shutdown_started
                .load(std::sync::atomic::Ordering::Acquire)
        {
            // Word that Swage is closing can stand behind this one.
            continue;
        }
        if let Some(item) = pending
            && !item.sending
        {
            match state.storage.begin_chat_delivery(item.id).await {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    recording_failure.get_or_insert(GatewayError::from(error));
                    continue;
                }
            }
        }
        let mut unconfirmed = None;
        let resumed_schedule_id = pending
            .filter(|item| !item.sending)
            .and_then(|item| item.schedule_id);
        let checked = pending.filter(|item| {
            !item.sending && (item.schedule_id.is_some() || !item.required_links.is_empty())
        });
        let entitled = if let Some(item) = checked {
            still_entitled(state, item, target).await
        } else {
            Ok(true)
        };
        let withdrawn = matches!(entitled, Ok(false));
        if stop_on_shutdown
            && !withdrawn
            && pending.is_some_and(|item| !item.sending)
            && state
                .turn_shutdown_started
                .load(std::sync::atomic::Ordering::Acquire)
        {
            if let Some(item) = pending
                && let Err(error) = state.storage.reset_chat_delivery(item.id).await
            {
                recording_failure.get_or_insert(GatewayError::from(error));
            }
            continue;
        }
        let continue_sending = || {
            !stop_on_shutdown
                || !state
                    .turn_shutdown_started
                    .load(std::sync::atomic::Ordering::Acquire)
        };
        let result = if pending.is_some_and(|item| item.sending)
            && *target != DeliveryTarget::LocalStorage
        {
            Err(DeliveryFailure {
                error: GatewayError::DeliveryFailed(
                    "Swage stopped before the destination confirmed the reply.".into(),
                ),
                unanswered: true,
                confirmed_parts: 0,
            })
        } else if entitled.is_err() {
            Ok(DeliveryOutcome::Stopped)
        } else if withdrawn {
            Ok(DeliveryOutcome::Withdrawn)
        } else if let Some(item) = checked
            && let DeliveryTarget::Channel {
                integration: ExternalChannelIntegration::Telegram,
                account,
                conversation,
            } = target
        {
            send_resumed_telegram(
                state,
                item,
                target,
                account,
                conversation,
                content,
                continue_sending,
            )
            .await
        } else {
            send_to_target(
                state,
                session_id,
                &attribution,
                target,
                content,
                question,
                resumed_schedule_id,
                continue_sending,
            )
            .await
        };
        if matches!(result, Ok(DeliveryOutcome::Stopped)) {
            if let Some(item) = pending
                && let Err(error) = state.storage.reset_chat_delivery(item.id).await
            {
                recording_failure.get_or_insert(GatewayError::from(error));
            }
            continue;
        }
        let (status, delivery_error) = match result {
            Ok(DeliveryOutcome::Sent {
                external_message_ids,
            }) => {
                deliveries.delivered.push(target.clone());
                deliveries.any_sent = true;
                deliveries.external_message_ids = external_message_ids;
                ("sent", None)
            }
            Ok(DeliveryOutcome::NotSent(why)) => {
                deliveries.delivered.push(target.clone());
                ("not_sent", Some(why.to_owned()))
            }
            Ok(DeliveryOutcome::Withdrawn) => {
                let reason = if pending.is_some_and(|item| !item.required_links.is_empty()) {
                    "This chat is no longer linked or no longer receives this report."
                } else {
                    WITHDRAWN_SCHEDULE_DESTINATION_REASON
                };
                let error = GatewayError::DeliveryFailed(reason.into());
                deliveries.failed.push(target.clone());
                let error_text = reason_words(&error);
                deliveries.error.get_or_insert(error);
                ("failed", Some(error_text))
            }
            Ok(DeliveryOutcome::Stopped) => unreachable!("handled before settlement"),
            Err(failure) if failure.unanswered || failure.confirmed_parts > 0 => {
                // A retry sends the whole reply, including any parts
                // already received before a later request was refused.
                deliveries.uncertain.push(target.clone());
                let reason = reason_words(&failure.error);
                unconfirmed = Some(failure);
                ("uncertain", Some(reason))
            }
            Err(failure) => {
                deliveries.failed.push(target.clone());
                let error_text = reason_words(&failure.error);
                deliveries.error.get_or_insert(failure.error);
                ("failed", Some(error_text))
            }
        };

        let recorded = match pending {
            Some(item) => state
                .storage
                .settle_chat_delivery(item.id, status, delivery_error)
                .await
                .map_err(GatewayError::from),
            None => {
                record_delivery(
                    state,
                    session_id,
                    attribution,
                    target.clone(),
                    content.to_owned(),
                    (status, delivery_error),
                )
                .await
            }
        };
        if let Err(record_error) = recorded {
            tracing::warn!(
                ?session_id,
                run_id = ?attribution.run_id(),
                turn_id = ?attribution.turn_id,
                error = %record_error,
                "failed to record delivery attempt"
            );
            recording_failure.get_or_insert(record_error);
        }
        // The next start sends the whole of a question that shutdown cut off.
        let sent_again = matches!(question, Some(ChatQuestion::Agent { .. }))
            && state
                .turn_shutdown_started
                .load(std::sync::atomic::Ordering::Acquire);
        if let Some(failure) = unconfirmed
            && !sent_again
            && attribution.schedule_run.is_none()
            && let (Some(session), Some(turn)) = (session_id, attribution.turn_id)
            && let Err(error) =
                reply::announce_uncertain(state, session, turn, target, &failure).await
        {
            tracing::warn!(%session, %turn, %error, "could not tell the conversation about an unconfirmed reply");
            recording_failure.get_or_insert(error);
        }
    }
    // Keep the original error for callers that need the cause of a failed send.
    deliveries.error = deliveries.error.or(recording_failure);
    deliveries
}

/// What produced the output being delivered: a scheduled run (with its
/// schedule) and the turn that ran it, a turn alone, or neither.
#[derive(Debug, Clone, Copy, Default)]
pub struct DeliveryAttribution {
    /// The scheduled run behind the output, with its schedule.
    pub schedule_run: Option<ScheduleRunAttribution>,
    pub turn_id: Option<Uuid>,
}

/// A scheduled run and the schedule it belongs to — a run is never named
/// without its schedule.
#[derive(Debug, Clone, Copy)]
pub struct ScheduleRunAttribution {
    pub run_id: Uuid,
    pub schedule_id: Uuid,
}

impl DeliveryAttribution {
    fn run_id(&self) -> Option<Uuid> {
        self.schedule_run.map(|run| run.run_id)
    }

    /// The delivery a module written under this attribution records: the
    /// schedule run's where one is behind the output, else the turn's, else
    /// none — every shape answered, so a new origin that sets neither is
    /// visible here rather than swallowed.
    pub fn module_delivery(
        &self,
        delivered_at: chrono::DateTime<chrono::Utc>,
    ) -> Option<ModuleDelivery> {
        match (self.schedule_run, self.turn_id) {
            (Some(run), _) => Some(ModuleDelivery::ScheduleRun {
                run_id: run.run_id,
                schedule_id: run.schedule_id,
                delivered_at,
            }),
            (None, Some(turn_id)) => Some(ModuleDelivery::Turn {
                turn_id,
                delivered_at,
            }),
            (None, None) => None,
        }
    }
}

/// Why something failed, without the label that a refused request is answered
/// under: a run and its deliveries were nobody's request.
pub(crate) fn reason_words(error: &GatewayError) -> String {
    match error {
        GatewayError::ValidationError(reason) => reason.clone(),
        error => error.to_string(),
    }
}

tokio::task_local! {
    // The client is pooled, but only this request saw the redirect.
    static REDIRECTED: std::cell::Cell<bool>;
}

pub(crate) fn delivery_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let _ = REDIRECTED.try_with(|seen| seen.set(true));
        reqwest::redirect::Policy::default().redirect(attempt)
    })
}

pub(crate) enum DeliveryRequestError {
    Request(reqwest::Error),
    AfterRedirect,
}

/// A receipt page cannot refuse the original POST. Even a failure to
/// connect to it leaves the outcome of that POST unknown.
pub(crate) async fn delivery_response(
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, DeliveryRequestError> {
    REDIRECTED
        .scope(std::cell::Cell::new(false), async {
            let response = request.send().await;
            if REDIRECTED.with(std::cell::Cell::get)
                && !response.as_ref().is_ok_and(|r| r.status().is_success())
            {
                return Err(DeliveryRequestError::AfterRedirect);
            }
            response.map_err(DeliveryRequestError::Request)
        })
        .await
}

/// A gateway got an invalid response from upstream or stopped waiting for
/// it. Neither status says whether the destination took the message.
pub(crate) fn missing_upstream_answer(status: reqwest::StatusCode) -> bool {
    matches!(
        status,
        reqwest::StatusCode::BAD_GATEWAY | reqwest::StatusCode::GATEWAY_TIMEOUT
    )
}

/// Why a message was not known to have been delivered.
pub(crate) struct DeliveryFailure {
    pub error: GatewayError,
    /// Whether it may have arrived all the same: it went out, and nothing
    /// said what became of it.
    pub unanswered: bool,
    /// Earlier parts of this same delivery that the destination accepted.
    confirmed_parts: usize,
}

impl<E: Into<GatewayError>> From<E> for DeliveryFailure {
    fn from(error: E) -> Self {
        Self {
            error: error.into(),
            unanswered: false,
            confirmed_parts: 0,
        }
    }
}

pub(crate) enum DeliveryOutcome {
    /// Stopped while preparing the request, or unable to find out whether the
    /// destination may have it. No part went out.
    Stopped,
    /// The destination was removed from its schedule before sending began.
    Withdrawn,
    Sent {
        external_message_ids: Vec<i64>,
    },
    /// The destination takes deliveries and sends none, and why.
    NotSent(&'static str),
}

/// Whether `account` is a Telegram bot that has a chat linked here or has had
/// its messages read here.
async fn names_a_known_bot(state: &AppState, account: &str) -> Result<bool, GatewayError> {
    let cursor = state.storage.get_channel_cursor("telegram", account);
    if cursor.await?.is_some() {
        return Ok(true);
    }
    let links = state.storage.list_channel_links().await?;
    Ok(links
        .iter()
        .any(|link| link.integration == "telegram" && link.account == account))
}

pub(crate) async fn deliver_to_target(
    state: &AppState,
    session_id: Option<Uuid>,
    attribution: &DeliveryAttribution,
    target: &DeliveryTarget,
    content: &str,
    verify_schedule: Option<Uuid>,
    continue_sending: impl Fn() -> bool,
) -> Result<DeliveryOutcome, DeliveryFailure> {
    send_to_target(
        state,
        session_id,
        attribution,
        target,
        content,
        None,
        verify_schedule,
        continue_sending,
    )
    .await
}

/// Whether the schedule to be checked, where there is one, still names
/// `target`.
async fn still_on(
    state: &AppState,
    schedule: Option<Uuid>,
    target: &DeliveryTarget,
) -> Result<bool, GatewayError> {
    match schedule {
        Some(schedule) => schedule_target_still_configured(state, schedule, target).await,
        None => Ok(true),
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_to_target(
    state: &AppState,
    session_id: Option<Uuid>,
    attribution: &DeliveryAttribution,
    target: &DeliveryTarget,
    content: &str,
    question: Option<ChatQuestion<'_>>,
    verify_schedule: Option<Uuid>,
    continue_sending: impl Fn() -> bool,
) -> Result<DeliveryOutcome, DeliveryFailure> {
    if !continue_sending() {
        return Ok(DeliveryOutcome::Stopped);
    }
    match target {
        DeliveryTarget::Channel {
            integration: ExternalChannelIntegration::DevDm | ExternalChannelIntegration::DevThread,
            ..
        } => Ok(DeliveryOutcome::NotSent(
            "development channel target is a deliberate no-op",
        )),
        DeliveryTarget::LocalStorage => Ok(DeliveryOutcome::Sent {
            external_message_ids: Vec::new(),
        }),
        DeliveryTarget::Surface { surface_id } => {
            let session_id = session_id.ok_or_else(|| {
                GatewayError::ValidationError(format!(
                    "surface delivery target {surface_id} needs a session, and this output came from none"
                ))
            })?;
            let session = state
                .storage
                .get_session(session_id)
                .await?
                .ok_or(GatewayError::ConversationNotFound { id: session_id })?;
            let surface = state.storage.get_page(*surface_id).await?.ok_or_else(|| {
                GatewayError::ValidationError(format!("no surface with id {surface_id}"))
            })?;
            if surface.session_id != session.id {
                return Err(GatewayError::ValidationError(format!(
                    "surface delivery target {surface_id} does not belong to the session"
                ))
                .into());
            }
            match still_on(state, verify_schedule, target).await {
                Ok(true) => {}
                Ok(false) => return Ok(DeliveryOutcome::Withdrawn),
                Err(_) => return Ok(DeliveryOutcome::Stopped),
            }
            if !continue_sending() {
                return Ok(DeliveryOutcome::Stopped);
            }
            crate::surface::write_surface_module(
                state,
                *surface_id,
                WriteSurfaceModuleRequest {
                    module_id: None,
                    kind: Some("document".into()),
                    source: content.to_string(),
                    expected_revision: None,
                },
                "delivery",
                attribution.module_delivery(chrono::Utc::now()),
            )
            .await?;
            Ok(DeliveryOutcome::Sent {
                external_message_ids: Vec::new(),
            })
        }
        DeliveryTarget::Channel {
            integration: ExternalChannelIntegration::Telegram,
            account,
            conversation,
        } => {
            let telegram = state.telegram.as_ref().ok_or_else(|| {
                GatewayError::ValidationError(
                    "Telegram is not set up on this gateway, which has no bot token".into(),
                )
            })?;
            // A question or notice can predate a value being registered.
            // Mask the whole message before Telegram splits it into parts.
            let mut text = content.to_owned();
            state.storage.registered_secret_values().mask(&mut text);
            // A schedule or a home address written by hand can name the bot
            // any way its writer liked. Only a chat of a bot Swage has met is
            // known to be out of another's reach.
            let sent = if let Some(question) = question {
                telegram
                    .send_question(state, account, conversation, &text, question)
                    .await
                    .map(Some)
            } else {
                let bot = names_a_known_bot(state, account)
                    .await?
                    .then_some(account.as_str());
                let token = telegram
                    .prepare_send(bot)
                    .await
                    .map_err(|error| DeliveryFailure {
                        unanswered: error.unanswered,
                        confirmed_parts: error.confirmed_parts,
                        error: error.into(),
                    })?;
                match still_on(state, verify_schedule, target).await {
                    Ok(true) => {}
                    Ok(false) => return Ok(DeliveryOutcome::Withdrawn),
                    Err(_) => return Ok(DeliveryOutcome::Stopped),
                }
                if !continue_sending() {
                    return Ok(DeliveryOutcome::Stopped);
                }
                telegram
                    .send_prepared(&token, conversation, &text, continue_sending)
                    .await
            };
            let sent = sent.map_err(|error| DeliveryFailure {
                unanswered: error.unanswered,
                confirmed_parts: error.confirmed_parts,
                error: error.into(),
            })?;
            let Some(external_message_ids) = sent else {
                return Ok(DeliveryOutcome::Stopped);
            };
            Ok(DeliveryOutcome::Sent {
                external_message_ids,
            })
        }
        DeliveryTarget::Webhook { url } => {
            let parsed = reqwest::Url::parse(url).map_err(|error| {
                GatewayError::ValidationError(format!(
                    "The destination is not a web address ({error})"
                ))
            })?;
            // A webhook's path and query often hold a key. Only name the
            // origin in the run, delivery problem and log.
            let origin = parsed.origin().ascii_serialization();
            let client = WEBHOOK_CLIENT.as_ref().map_err(|reason| {
                GatewayError::DeliveryFailed(format!(
                    "nothing could be sent to a web address from here ({reason})"
                ))
            })?;
            let mut content = content.to_owned();
            state.storage.registered_secret_values().mask(&mut content);
            match still_on(state, verify_schedule, target).await {
                Ok(true) => {}
                Ok(false) => return Ok(DeliveryOutcome::Withdrawn),
                Err(_) => return Ok(DeliveryOutcome::Stopped),
            }
            if !continue_sending() {
                return Ok(DeliveryOutcome::Stopped);
            }
            let request = client.post(parsed).json(&serde_json::json!({
                "session_id": session_id,
                "content": content,
            }));
            let response = delivery_response(request)
                .await
                .map_err(|error| {
                    let DeliveryRequestError::Request(error) = error else {
                        return DeliveryFailure {
                            error: GatewayError::DeliveryFailed(format!(
                                "the web address {origin} redirected the request but delivery was not confirmed"
                            )),
                            unanswered: true,
                            confirmed_parts: 0,
                        };
                    };
                    let unsent = error.is_connect() || error.is_builder();
                    let problem = if unsent {
                        "could not be reached"
                    } else if error.is_timeout() {
                        "did not answer in time"
                    } else {
                        "gave no answer"
                    };
                    DeliveryFailure {
                        error: GatewayError::DeliveryFailed(format!(
                            "the web address {origin} {problem}"
                        )),
                        unanswered: !unsent,
                        confirmed_parts: 0,
                    }
                })?;

            if missing_upstream_answer(response.status()) {
                return Err(DeliveryFailure {
                    error: GatewayError::DeliveryFailed(format!(
                        "the web address {origin} gave no answer through its gateway (status {})",
                        response.status()
                    )),
                    unanswered: true,
                    confirmed_parts: 0,
                });
            }
            if !response.status().is_success() {
                return Err(GatewayError::DeliveryFailed(format!(
                    "the web address {origin} did not take it, and answered with status {}",
                    response.status()
                ))
                .into());
            }

            Ok(DeliveryOutcome::Sent {
                external_message_ids: Vec::new(),
            })
        }
    }
}

/// Re-check the link, schedule, shutdown and newly registered secrets
/// before each part of a resumed reply.
async fn send_resumed_telegram(
    state: &AppState,
    item: &ChatDelivery,
    target: &DeliveryTarget,
    account: &str,
    conversation: &str,
    content: &str,
    continue_sending: impl Fn() -> bool,
) -> Result<DeliveryOutcome, DeliveryFailure> {
    let telegram = state.telegram.as_ref().ok_or_else(|| {
        GatewayError::ValidationError(
            "Telegram is not set up on this gateway, which has no bot token".into(),
        )
    })?;
    let bot = names_a_known_bot(state, account).await?.then_some(account);
    let mut text = content.to_owned();
    let mut sent_bytes = 0usize;
    let mut confirmed_parts = 0usize;
    let mut external_message_ids = Vec::new();
    let mut checked_secrets = None;

    while sent_bytes < text.len() || (text.is_empty() && confirmed_parts == 0) {
        if !continue_sending() {
            if confirmed_parts == 0 {
                return Ok(DeliveryOutcome::Stopped);
            }
            return Err(DeliveryFailure {
                error: GatewayError::DeliveryFailed(format!(
                    "Telegram confirmed the reply up to part {confirmed_parts}. Sending stopped before the next part."
                )),
                unanswered: false,
                confirmed_parts,
            });
        }
        let secrets = state.storage.registered_secret_values().current();
        if checked_secrets
            .as_ref()
            .is_none_or(|previous| !std::sync::Arc::ptr_eq(previous, &secrets))
        {
            if !secrets.is_empty() {
                let mut masked = text.clone();
                if swage_core::secret_masking::mask_record_text(&mut masked, &secrets) {
                    if sent_bytes == 0 {
                        text = masked;
                    } else {
                        let Some(prefix) = text.get(..sent_bytes) else {
                            return Err(DeliveryFailure {
                                error: GatewayError::DeliveryFailed(format!(
                                    "Telegram confirmed the reply up to part {confirmed_parts}. A newly saved secret overlaps the part already sent. Swage could not safely send the rest."
                                )),
                                unanswered: false,
                                confirmed_parts,
                            });
                        };
                        let mut received = prefix.to_owned();
                        swage_core::secret_masking::mask_record_text(&mut received, &secrets);
                        if !masked.starts_with(&received) || received.len() == masked.len() {
                            return Err(DeliveryFailure {
                                error: GatewayError::DeliveryFailed(format!(
                                    "Telegram confirmed the reply up to part {confirmed_parts}. A newly saved secret overlaps the part already sent. Swage could not safely send the rest."
                                )),
                                unanswered: false,
                                confirmed_parts,
                            });
                        }
                        sent_bytes = received.len();
                        text = masked;
                    }
                }
            }
            checked_secrets = Some(secrets);
        }
        let remaining = text.get(sent_bytes..).unwrap_or("");
        let part = crate::telegram::first_part(remaining);
        let part_len = part.len();
        let token = match telegram.prepare_send(bot).await {
            Ok(token) => token,
            Err(error) => {
                let message = if confirmed_parts > 0 {
                    format!("Telegram confirmed the reply up to part {confirmed_parts}. {error}")
                } else {
                    error.to_string()
                };
                return Err(DeliveryFailure {
                    unanswered: error.unanswered,
                    confirmed_parts,
                    error: GatewayError::DeliveryFailed(message),
                });
            }
        };
        let entitled = still_entitled(state, item, target).await;
        if let Err(error) = &entitled {
            if confirmed_parts == 0 {
                return Ok(DeliveryOutcome::Stopped);
            }
            return Err(DeliveryFailure {
                error: GatewayError::DeliveryFailed(format!(
                    "Telegram confirmed the reply up to part {confirmed_parts}. Swage could not check that the chat may have the rest: {error}"
                )),
                unanswered: false,
                confirmed_parts,
            });
        }
        if matches!(entitled, Ok(false)) {
            if confirmed_parts == 0 {
                return Ok(DeliveryOutcome::Withdrawn);
            }
            return Err(DeliveryFailure {
                error: GatewayError::DeliveryFailed(format!(
                    "Telegram confirmed the reply up to part {confirmed_parts}. This chat was unlinked or removed from the schedule before the rest was sent."
                )),
                unanswered: false,
                confirmed_parts,
            });
        }
        if !continue_sending() {
            if confirmed_parts == 0 {
                return Ok(DeliveryOutcome::Stopped);
            }
            return Err(DeliveryFailure {
                error: GatewayError::DeliveryFailed(format!(
                    "Telegram confirmed the reply up to part {confirmed_parts}. Sending stopped before the next part."
                )),
                unanswered: false,
                confirmed_parts,
            });
        }
        let sent = telegram
            .send_prepared(&token, conversation, part, &continue_sending)
            .await;
        match sent {
            Ok(None) => {
                if confirmed_parts == 0 {
                    return Ok(DeliveryOutcome::Stopped);
                }
                return Err(DeliveryFailure {
                    error: GatewayError::DeliveryFailed(format!(
                        "Telegram confirmed the reply up to part {confirmed_parts}. Sending stopped before the next part."
                    )),
                    unanswered: false,
                    confirmed_parts,
                });
            }
            Ok(Some(ids)) => {
                external_message_ids.extend(ids);
                confirmed_parts += 1;
                sent_bytes += part_len;
                if text.is_empty() {
                    break;
                }
            }
            Err(error) => {
                let total_confirmed = confirmed_parts + error.confirmed_parts;
                let message = if confirmed_parts > 0 {
                    format!("Telegram confirmed the reply up to part {confirmed_parts}. {error}")
                } else {
                    error.to_string()
                };
                return Err(DeliveryFailure {
                    unanswered: error.unanswered,
                    confirmed_parts: total_confirmed,
                    error: GatewayError::DeliveryFailed(message),
                });
            }
        }
    }

    Ok(DeliveryOutcome::Sent {
        external_message_ids,
    })
}

async fn record_delivery(
    state: &AppState,
    session_id: Option<Uuid>,
    attribution: DeliveryAttribution,
    target: DeliveryTarget,
    content: String,
    (status, error): (&str, Option<String>),
) -> Result<(), GatewayError> {
    let target_json = serde_json::to_value(&target).map_err(|error| {
        GatewayError::ValidationError(format!("failed to serialise delivery target: {error}"))
    })?;
    state
        .storage
        .create_delivery_record(NewDeliveryRecord {
            session_id,
            run_id: attribution.run_id(),
            turn_id: attribution.turn_id,
            target: target_json,
            content,
            status: status.to_string(),
            error,
        })
        .await?;
    Ok(())
}

/// Record why a schedule produced no output delivery before it reached a
/// target. The schedule run is the durable owner when no session exists.
pub async fn record_no_delivery(
    state: &AppState,
    run_id: Uuid,
    reason: impl Into<String>,
) -> Result<(), GatewayError> {
    state
        .storage
        .create_delivery_record(NewDeliveryRecord {
            session_id: None,
            run_id: Some(run_id),
            turn_id: None,
            target: serde_json::json!({ "kind": "no_delivery" }),
            content: String::new(),
            status: "not_delivered".into(),
            error: Some(reason.into()),
        })
        .await?;
    Ok(())
}

fn parse_delivery_target(target: serde_json::Value) -> Option<DeliveryTarget> {
    serde_json::from_value(target).ok()
}

#[cfg(test)]
mod reply_tests;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::test_support::make_state_with_session;
    use swage_core::{FinishReason, StreamChunk};
    use swage_storage::{
        AuditStore, ChannelLinkStore, ScheduleStore, SessionStore, SurfaceStore, ThreadStore,
        TopicStore,
    };
    use tokio::net::TcpListener;

    async fn assert_webhook_delivery_failure(url: String) -> String {
        let (mut state, _) = make_state_with_session(vec![]).await;
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let session_id = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap()
            .id;
        state.storage = storage.clone();
        state.topic_store = storage;
        let error = deliver_to_targets(
            &state,
            session_id,
            DeliveryAttribution {
                schedule_run: None,
                turn_id: None,
            },
            &[DeliveryTarget::Webhook { url }],
            "The produced output",
        )
        .await
        .expect_err("webhook delivery must fail");
        assert_eq!(
            serde_json::to_value(crate::error::error_code(&error)).unwrap(),
            "delivery_failed"
        );
        assert!(error.to_string().contains("the web address"));
        assert!(!error.to_string().contains("validation error"));
        assert!(!error.is_retriable());
        let records = state
            .storage
            .list_delivery_records_by_session(session_id)
            .await
            .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].status, "failed");
        assert_eq!(
            records[0].error.as_deref(),
            Some(error.to_string().as_str())
        );
        let api_error = crate::error::ApiError::from(error);
        assert_eq!(api_error.status(), axum::http::StatusCode::BAD_GATEWAY);
        api_error.message().to_owned()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unreachable_webhook_reports_a_delivery_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        assert_webhook_delivery_failure(format!("http://{address}/")).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unsuccessful_webhook_status_reports_a_delivery_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/",
            axum::routing::post(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let message = assert_webhook_delivery_failure(format!("http://{address}/")).await;
        server.abort();
        assert!(message.contains("status 503"), "{message}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn developer_routes_accept_busy_session_inputs_in_the_shared_queue() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("channels.db");
        let storage = Arc::new(swage_storage::SqliteStorage::open(&database).unwrap());
        let state = AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(crate::test_support::MockProvider::new(vec![
                swage_core::StreamChunk::Delta {
                    content: "shared reply".into(),
                },
                swage_core::StreamChunk::Done {
                    finish_reason: None,
                },
            ])),
            Default::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let linked = crate::onboarding::create_channel_link(
            &state,
            crate::onboarding::CreateChannelLinkRequest {
                integration: "dev_dm".into(),
                account: "account".into(),
                conversation: "person".into(),
                topic_id: None,
                agent_id: None,
                home_target: None,
            },
        )
        .await
        .unwrap();
        let session_id = linked.session_id.unwrap();
        let active =
            crate::automated_turn::create_placeholder_turn(&state, session_id, "gateway", "active")
                .await
                .unwrap();
        for (integration, conversation) in [
            (ExternalChannelIntegration::DevDm, "person"),
            (ExternalChannelIntegration::DevThread, "room/thread"),
        ] {
            state.channel_routes.lock().await.insert(
                ChannelOrigin {
                    integration,
                    account: "account".into(),
                    conversation: conversation.into(),
                },
                session_id,
            );
        }
        state
            .occupy_session(session_id, tokio_util::sync::CancellationToken::new())
            .await;
        let dm = handle_dev_dm_inbound(
            &state,
            DevDmInboundRequest {
                account: "account".into(),
                user_id: "person".into(),
                text: "first".into(),
                routing: DeliveryRoutingRequest {
                    store_local_output: true,
                    ..Default::default()
                },
            },
        )
        .await;
        let thread = handle_dev_thread_inbound(
            &state,
            DevThreadInboundRequest {
                account: "account".into(),
                channel_id: "room".into(),
                thread_id: "thread".into(),
                text: "second".into(),
                routing: DeliveryRoutingRequest {
                    store_local_output: true,
                    ..Default::default()
                },
            },
        )
        .await;
        assert!(
            dm.is_ok() && thread.is_ok(),
            "busy developer routes must accept input: dm={dm:?}, thread={thread:?}"
        );
        let queued = state
            .storage
            .list_queued_turn_inputs(session_id)
            .await
            .unwrap();
        assert_eq!(
            queued
                .iter()
                .map(|row| (row.content.as_str(), row.origin))
                .collect::<Vec<_>>(),
            vec![
                ("first", swage_storage::MessageOrigin::User),
                ("second", swage_storage::MessageOrigin::User)
            ]
        );
        state
            .storage
            .update_turn_state(active, swage_storage::TurnState::Completed)
            .await
            .unwrap();
        drop(state);
        drop(storage);
        let reopened = Arc::new(swage_storage::SqliteStorage::open(&database).unwrap());
        let rebuilt = AppState::for_test(
            reopened.clone(),
            reopened,
            Arc::new(crate::test_support::MockProvider::new(vec![
                swage_core::StreamChunk::Delta {
                    content: "shared reply".into(),
                },
                swage_core::StreamChunk::Done {
                    finish_reason: None,
                },
            ])),
            Default::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        crate::turn_queue::drain_queue(&rebuilt, session_id)
            .await
            .unwrap();
        let deliveries = rebuilt.storage.list_delivery_records().await.unwrap();
        assert_eq!(
            deliveries
                .iter()
                .map(
                    |record| serde_json::from_value::<DeliveryTarget>(record.target.clone())
                        .unwrap()
                )
                .collect::<std::collections::HashSet<_>>(),
            [
                DeliveryTarget::Channel {
                    integration: ExternalChannelIntegration::DevDm,
                    account: "account".into(),
                    conversation: "person".into()
                },
                DeliveryTarget::Channel {
                    integration: ExternalChannelIntegration::DevThread,
                    account: "account".into(),
                    conversation: "room/thread".into()
                },
                DeliveryTarget::LocalStorage,
            ]
            .into_iter()
            .collect(),
            "each originating channel and the shared local target must receive the reply"
        );
        assert_eq!(
            deliveries.len(),
            3,
            "two origins share one local output, with one delivery per target"
        );
        assert!(
            deliveries
                .iter()
                .all(|delivery| delivery.content == "shared reply")
        );
    }

    /// Blocks inbound content that says `BLOCK`.
    struct BlockingGuard;

    #[async_trait::async_trait]
    impl swage_hook::Hook for BlockingGuard {
        fn name(&self) -> &str {
            "blocking-guard"
        }
        async fn execute(&self, event: &swage_hook::HookEvent) -> swage_hook::HookOutcome {
            match event {
                swage_hook::HookEvent::BeforeInbound { content } if content.contains("BLOCK") => {
                    swage_hook::HookOutcome::Block("blocked".into())
                }
                _ => swage_hook::HookOutcome::Continue,
            }
        }
    }

    /// A chat whose queued message is refused at admission is told so, and
    /// not sent the reply the rest of its batch got. Its inbox row names the
    /// refused turn that presented it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_channel_message_is_not_sent_its_batchs_reply() {
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let mut state = AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(crate::test_support::MockProvider::new(vec![
                StreamChunk::Delta {
                    content: "shared reply".into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ])),
            Default::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let mut hooks = swage_hook::HookRegistry::new();
        hooks.register(swage_hook::HookRegistration::new(Arc::new(BlockingGuard)));
        state.hook_registry = Some(Arc::new(hooks));
        let linked = crate::onboarding::create_channel_link(
            &state,
            crate::onboarding::CreateChannelLinkRequest {
                integration: "dev_dm".into(),
                account: "account".into(),
                conversation: "one".into(),
                topic_id: None,
                agent_id: None,
                home_target: None,
            },
        )
        .await
        .unwrap();
        let session = linked.session_id.unwrap();
        let thread = resolve_thread_for_session(state.storage.as_ref(), session, None)
            .await
            .unwrap();
        state
            .occupy_session(session, tokio_util::sync::CancellationToken::new())
            .await;
        let mut inbox = Vec::new();
        for (conversation, content) in [("one", "hello"), ("two", "BLOCK this")] {
            state
                .storage
                .upsert_channel_link(swage_storage::NewChannelLink {
                    integration: "dev_dm".into(),
                    account: "account".into(),
                    conversation: conversation.into(),
                    topic_id: linked.topic_id,
                    agent_id: "gateway".into(),
                    session_id: Some(session),
                    home_target: None,
                })
                .await
                .unwrap();
            state
                .storage
                .ingest_channel_inbound(
                    vec![swage_storage::NewChannelInboundMessage {
                        integration: "dev_dm".into(),
                        account: "account".into(),
                        conversation: conversation.into(),
                        external_id: conversation.into(),
                        sender: "person".into(),
                        content: content.into(),
                        ..Default::default()
                    }],
                    "dev_dm",
                    "account",
                    "1",
                )
                .await
                .unwrap();
            let rows = state
                .storage
                .list_pending_by_origin(PendingChannelOrigin {
                    integration: "dev_dm".into(),
                    account: "account".into(),
                    conversation: conversation.into(),
                })
                .await
                .unwrap();
            inbox.extend(rows.iter().map(|row| row.id));
            queue_channel_rows(&state, session, thread.id, rows)
                .await
                .unwrap();
        }
        state.vacate_session(session).await;
        let ran = crate::turn_queue::drain_queue(&state, session)
            .await
            .unwrap()
            .expect("the admitted message runs");

        let mut delivered: Vec<(DeliveryTarget, String)> = state
            .storage
            .list_delivery_records()
            .await
            .unwrap()
            .into_iter()
            .map(|record| {
                (
                    serde_json::from_value(record.target).unwrap(),
                    record.content,
                )
            })
            .collect();
        delivered.sort_by_key(|(_, content)| content.starts_with("No answer"));
        let chat = |conversation: &str| DeliveryTarget::Channel {
            integration: ExternalChannelIntegration::DevDm,
            account: "account".into(),
            conversation: conversation.into(),
        };
        assert_eq!(delivered.len(), 2, "{delivered:?}");
        assert_eq!(delivered[0], (chat("one"), "shared reply".into()));
        assert_eq!(delivered[1].0, chat("two"));
        assert!(
            delivered[1]
                .1
                .starts_with("No answer came to your message. It was not let through:"),
            "{delivered:?}"
        );
        let presented = state
            .storage
            .list_channel_messages_by_turn(ran)
            .await
            .unwrap();
        assert_eq!(
            presented.iter().map(|row| row.id).collect::<Vec<_>>(),
            [inbox[0]]
        );
        let refused = state.storage.list_pending_channel_messages().await.unwrap();
        assert!(refused.is_empty(), "the refused row stays presented");
        let refused_turn = state
            .storage
            .list_turns_by_thread(thread.id)
            .await
            .unwrap()
            .into_iter()
            .find(|turn| turn.id != ran && turn.state == swage_storage::TurnState::Failed)
            .expect("the refused message's turn");
        assert_eq!(
            state
                .storage
                .list_channel_messages_by_turn(refused_turn.id)
                .await
                .unwrap()
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            [inbox[1]],
            "the refused row names the turn that presented it"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shared_channel_targets_receive_one_delivery_per_drained_turn() {
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(crate::test_support::MockProvider::new(vec![
                StreamChunk::Delta {
                    content: "shared reply".into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ])),
            Default::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let linked = crate::onboarding::create_channel_link(
            &state,
            crate::onboarding::CreateChannelLinkRequest {
                integration: "dev_dm".into(),
                account: "account".into(),
                conversation: "one".into(),
                topic_id: None,
                agent_id: None,
                home_target: None,
            },
        )
        .await
        .unwrap();
        let session = linked.session_id.unwrap();
        let thread = resolve_thread_for_session(state.storage.as_ref(), session, None)
            .await
            .unwrap();
        state
            .occupy_session(session, tokio_util::sync::CancellationToken::new())
            .await;
        for conversation in ["one", "two"] {
            state
                .storage
                .upsert_channel_link(swage_storage::NewChannelLink {
                    integration: "dev_dm".into(),
                    account: "account".into(),
                    conversation: conversation.into(),
                    topic_id: linked.topic_id,
                    agent_id: "gateway".into(),
                    session_id: Some(session),
                    home_target: Some(serde_json::to_value(DeliveryTarget::LocalStorage).unwrap()),
                })
                .await
                .unwrap();
            state
                .storage
                .ingest_channel_inbound(
                    vec![swage_storage::NewChannelInboundMessage {
                        integration: "dev_dm".into(),
                        account: "account".into(),
                        conversation: conversation.into(),
                        external_id: conversation.into(),
                        sender: "person".into(),
                        content: conversation.into(),
                        ..Default::default()
                    }],
                    "dev_dm",
                    "account",
                    "1",
                )
                .await
                .unwrap();
            let rows = state
                .storage
                .list_pending_by_origin(PendingChannelOrigin {
                    integration: "dev_dm".into(),
                    account: "account".into(),
                    conversation: conversation.into(),
                })
                .await
                .unwrap();
            queue_channel_rows(&state, session, thread.id, rows)
                .await
                .unwrap();
        }
        state.vacate_session(session).await;
        crate::turn_queue::drain_queue(&state, session)
            .await
            .unwrap();
        let deliveries = state.storage.list_delivery_records().await.unwrap();
        assert_eq!(
            deliveries
                .iter()
                .map(
                    |record| serde_json::from_value::<DeliveryTarget>(record.target.clone())
                        .unwrap()
                )
                .collect::<std::collections::HashSet<_>>(),
            [
                DeliveryTarget::Channel {
                    integration: ExternalChannelIntegration::DevDm,
                    account: "account".into(),
                    conversation: "one".into()
                },
                DeliveryTarget::Channel {
                    integration: ExternalChannelIntegration::DevDm,
                    account: "account".into(),
                    conversation: "two".into()
                },
                DeliveryTarget::LocalStorage,
            ]
            .into_iter()
            .collect(),
            "each originating channel and the shared local target must receive the reply"
        );
        assert_eq!(
            deliveries.len(),
            3,
            "two origins with one shared target must deliver to three distinct targets"
        );
        assert!(
            deliveries
                .iter()
                .all(|record| record.content == "shared reply")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn interleaved_channel_origins_keep_session_arrival_order() {
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            Default::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let linked = crate::onboarding::create_channel_link(
            &state,
            crate::onboarding::CreateChannelLinkRequest {
                integration: "dev_dm".into(),
                account: "account".into(),
                conversation: "a".into(),
                topic_id: None,
                agent_id: None,
                home_target: None,
            },
        )
        .await
        .unwrap();
        let session = linked.session_id.unwrap();
        state
            .storage
            .upsert_channel_link(swage_storage::NewChannelLink {
                integration: "dev_dm".into(),
                account: "account".into(),
                conversation: "b".into(),
                topic_id: linked.topic_id,
                agent_id: "gateway".into(),
                session_id: Some(session),
                home_target: None,
            })
            .await
            .unwrap();
        state
            .occupy_session(session, tokio_util::sync::CancellationToken::new())
            .await;
        state
            .storage
            .ingest_channel_inbound(
                [("a", "A1"), ("b", "B1"), ("a", "A2")]
                    .into_iter()
                    .map(
                        |(conversation, content)| swage_storage::NewChannelInboundMessage {
                            integration: "dev_dm".into(),
                            account: "account".into(),
                            conversation: conversation.into(),
                            external_id: content.into(),
                            sender: "person".into(),
                            content: content.into(),
                            ..Default::default()
                        },
                    )
                    .collect(),
                "dev_dm",
                "account",
                "1",
            )
            .await
            .unwrap();
        drain_channel_queue_checked(&state).await.unwrap();
        let queued = state
            .storage
            .list_queued_turn_inputs(session)
            .await
            .unwrap();
        assert_eq!(
            queued
                .iter()
                .map(|input| input.content.as_str())
                .collect::<Vec<_>>(),
            ["A1", "B1", "A2"],
            "shared session inputs must keep cross-origin arrival order"
        );
        assert!(
            queued
                .iter()
                .all(|input| input.channel_message_ids.len() == 1)
        );
        drain_channel_queue_checked(&state).await.unwrap();
        assert_eq!(
            state
                .storage
                .list_queued_turn_inputs(session)
                .await
                .unwrap()
                .len(),
            3,
            "transferred inbox messages must not be queued twice"
        );
    }

    #[test]
    fn home_target_defaults_to_origin() {
        let origin = ChannelOrigin {
            integration: ExternalChannelIntegration::DevThread,
            account: "ops".into(),
            conversation: "room/thread".into(),
        };

        assert_eq!(
            origin.home_target(),
            DeliveryTarget::Channel {
                integration: ExternalChannelIntegration::DevThread,
                account: "ops".into(),
                conversation: "room/thread".into(),
            }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_channel_default_is_recorded_after_its_root_thread_exists() {
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let topic = TopicStore::create(
            storage.as_ref(),
            swage_storage::NewTopic {
                name: "Channel defaults".into(),
                slug: "channel-defaults".into(),
            },
        )
        .await
        .unwrap();
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let owner = storage
            .create_session(NewSession {
                topic_id: topic.id,
                agent_id: "gateway".into(),
                origin: swage_storage::SessionOrigin::Direct,
                metadata: None,
                active_workspace_attachment_id: None,
            })
            .await
            .unwrap();
        let surface = crate::surface::create_surface(
            &state,
            owner.id,
            swage_protocol::client::surface::CreateSurfaceRequest {
                title: "Channel board".into(),
                library_entry_id: None,
            },
            "user",
        )
        .await
        .unwrap();
        let entry = crate::surface::save_surface_to_library(
            &state,
            surface.id,
            swage_protocol::client::surface::SaveSurfaceToLibraryRequest {
                name: "Channel board".into(),
                description: "A board opened for channel sessions".into(),
                tags: vec![],
            },
            "user",
        )
        .await
        .unwrap();
        storage
            .add_topic_default_entry(topic.id, entry.id)
            .await
            .unwrap();
        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER require_root_for_seed_audit BEFORE INSERT ON audit_events
             WHEN NEW.event_kind = 'surface_created' AND NOT EXISTS
               (SELECT 1 FROM threads WHERE session_id = NEW.session_id)
             BEGIN SELECT RAISE(ABORT, 'root thread missing at surface audit'); END;",
                )
            })
            .await
            .unwrap();
        let origin = ChannelOrigin {
            integration: ExternalChannelIntegration::DevDm,
            account: "workspace".into(),
            conversation: "channel-board".into(),
        };
        storage
            .upsert_channel_link(swage_storage::NewChannelLink {
                integration: origin.integration.as_metadata_value().into(),
                account: origin.account.clone(),
                conversation: origin.conversation.clone(),
                topic_id: topic.id,
                agent_id: "gateway".into(),
                session_id: None,
                home_target: None,
            })
            .await
            .unwrap();

        let session_id =
            ensure_session_for_origin(&state, &origin, SessionResolutionPolicy::LinkedOnly)
                .await
                .unwrap();
        assert_eq!(storage.list_by_session(session_id).await.unwrap().len(), 1);
        let surfaces = storage.list_surfaces_by_session(session_id).await.unwrap();
        assert_eq!(surfaces.len(), 1);
        let events = storage
            .list_audit_events_by_session(session_id)
            .await
            .unwrap();
        assert!(
            events
                .iter()
                .any(|event| event.event_kind == "surface_created"
                    && event.entity_id == surfaces[0].id.to_string()),
            "the channel seed has a creation event after its root thread"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unlinked_channel_opens_with_a_root_thread_in_the_general_scope() {
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let general = storage.general_scope().await.unwrap();
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let origin = ChannelOrigin {
            integration: ExternalChannelIntegration::DevDm,
            account: "workspace".into(),
            conversation: "unlinked".into(),
        };

        let session_id =
            ensure_session_for_origin(&state, &origin, SessionResolutionPolicy::AllowDefaultTopic)
                .await
                .unwrap();
        let session = storage.get_session(session_id).await.unwrap().unwrap();
        assert_eq!(session.topic_id, general.id);
        assert_eq!(
            storage.list_by_session(session_id).await.unwrap().len(),
            1,
            "the unlinked branch uses the channel opening sequence with a root thread"
        );
        assert!(
            storage
                .list_surfaces_by_session(session_id)
                .await
                .unwrap()
                .is_empty(),
            "no default surfaces were selected for General"
        );
    }

    #[test]
    fn resolve_delivery_targets_deduplicates_overlapping_rules() {
        let origin = ChannelOrigin {
            integration: ExternalChannelIntegration::DevDm,
            account: "workspace".into(),
            conversation: "alice".into(),
        };

        let targets = resolve_delivery_targets(
            Some(&origin),
            DeliveryRoutingRequest {
                deliver_to_origin: true,
                home_target: Some(origin.home_target()),
                explicit_targets: vec![origin.home_target()],
                store_local_output: true,
            },
        )
        .expect("targets");

        assert_eq!(
            targets,
            vec![origin.home_target(), DeliveryTarget::LocalStorage]
        );
    }

    #[test]
    fn resolve_delivery_targets_rejects_empty_resolution() {
        let origin = ChannelOrigin {
            integration: ExternalChannelIntegration::DevDm,
            account: "workspace".into(),
            conversation: "alice".into(),
        };

        let error = resolve_delivery_targets(
            Some(&origin),
            DeliveryRoutingRequest {
                deliver_to_origin: false,
                home_target: None,
                explicit_targets: Vec::new(),
                store_local_output: false,
            },
        )
        .expect_err("empty routing should fail");

        assert!(error.to_string().contains("resolved no targets"));
    }

    #[test]
    fn resolve_delivery_targets_rejects_origin_delivery_without_origin_context() {
        let error = resolve_delivery_targets(
            None,
            DeliveryRoutingRequest {
                deliver_to_origin: true,
                home_target: None,
                explicit_targets: Vec::new(),
                store_local_output: false,
            },
        )
        .expect_err("missing origin should fail");

        assert!(error.to_string().contains("without an origin"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn channel_status_counts_only_sent_deliveries() {
        let (mut state, _) = make_state_with_session(vec![]).await;
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("general scope");
        let session_id = storage
            .create_session(NewSession {
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .expect("session")
            .id;
        state.storage = storage.clone();
        state.topic_store = storage;
        let target = DeliveryTarget::Channel {
            integration: ExternalChannelIntegration::DevDm,
            account: "workspace".into(),
            conversation: "alice".into(),
        };
        for (status, error) in [
            ("sent", None),
            ("not_sent", Some("deliberate no-op".to_string())),
            ("failed", Some("delivery failed".to_string())),
        ] {
            record_delivery(
                &state,
                Some(session_id),
                DeliveryAttribution::default(),
                target.clone(),
                format!("{status} payload"),
                (status, error),
            )
            .await
            .expect("record delivery status");
        }
        let sent_at = state
            .storage
            .list_delivery_records()
            .await
            .expect("list delivery records")
            .into_iter()
            .find(|record| record.status == "sent")
            .expect("sent delivery record")
            .delivered_at;

        let statuses = list_channel_statuses(&state).await.unwrap();
        let dev_dm = statuses
            .channels
            .iter()
            .find(|channel| channel.integration == "dev_dm")
            .expect("dev_dm status");

        assert_eq!(dev_dm.delivery_count, 1);
        assert_eq!(dev_dm.last_delivery_at, Some(sent_at));
    }

    /// The attribution answers every shape: a schedule run's delivery where
    /// a run is behind the output, a turn's where only a turn is, none where
    /// neither — nothing falls through.
    #[test]
    fn a_delivery_attribution_names_the_schedule_run_or_the_turn_behind_it() {
        let at = chrono::Utc::now();
        let run = ScheduleRunAttribution {
            run_id: Uuid::new_v4(),
            schedule_id: Uuid::new_v4(),
        };
        let turn_id = Uuid::new_v4();
        assert_eq!(
            DeliveryAttribution {
                schedule_run: Some(run),
                turn_id: Some(turn_id),
            }
            .module_delivery(at),
            Some(ModuleDelivery::ScheduleRun {
                run_id: run.run_id,
                schedule_id: run.schedule_id,
                delivered_at: at,
            })
        );
        assert_eq!(
            DeliveryAttribution {
                schedule_run: None,
                turn_id: Some(turn_id),
            }
            .module_delivery(at),
            Some(ModuleDelivery::Turn {
                turn_id,
                delivered_at: at,
            })
        );
        assert_eq!(DeliveryAttribution::default().module_delivery(at), None);
    }

    /// A surface target reached through the shared delivery path records
    /// the schedule run, or the turn, that produced the output.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_surface_delivery_records_the_schedule_run_or_the_turn_behind_it() {
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            Default::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let topic = storage.general_scope().await.unwrap();
        let session_id = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap()
            .id;
        let surface = crate::surface::create_surface(
            &state,
            session_id,
            swage_protocol::client::surface::CreateSurfaceRequest {
                title: "Deliveries".into(),
                library_entry_id: None,
            },
            "user",
        )
        .await
        .unwrap();
        let targets = [DeliveryTarget::Surface {
            surface_id: surface.id,
        }];
        // The delivery record names real rows: a schedule's run and the
        // turn that ran it.
        let schedule = storage
            .create_schedule(swage_storage::model::NewSchedule {
                id: Uuid::new_v4(),
                message: "Deliver the digest".into(),
                status: swage_storage::model::ScheduleStatus::Active,
                kind: swage_storage::model::ScheduleKind::Interval,
                expression: "every 5 minutes".into(),
                session_policy: swage_storage::model::SessionPolicy::Continuation { session_id },
                creator: swage_storage::model::ScheduleCreator::User,
                delivery_routing: serde_json::json!({}),
                gate: None,
                script: None,
                next_run_at: None,
                last_run_at: None,
                limits_handed_on: None,
            })
            .await
            .unwrap();
        let run = ScheduleRunAttribution {
            run_id: storage
                .create_schedule_run(swage_storage::model::NewScheduleRun::pending(
                    schedule.id,
                    swage_storage::model::ScheduleRunTrigger::Tick,
                    None,
                ))
                .await
                .unwrap()
                .id,
            schedule_id: schedule.id,
        };
        ThreadStore::create(
            &*storage,
            swage_storage::model::NewThread {
                session_id,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap();
        let turn_id =
            crate::automated_turn::create_placeholder_turn(&state, session_id, "gateway", "run")
                .await
                .unwrap();
        deliver_to_targets(
            &state,
            session_id,
            DeliveryAttribution {
                schedule_run: Some(run),
                turn_id: Some(turn_id),
            },
            &targets,
            "# The run's output",
        )
        .await
        .unwrap();
        deliver_to_targets(
            &state,
            session_id,
            DeliveryAttribution {
                schedule_run: None,
                turn_id: Some(turn_id),
            },
            &targets,
            "# A routed response",
        )
        .await
        .unwrap();

        let modules = storage.list_surface_modules(surface.id).await.unwrap();
        assert_eq!(modules.len(), 2);
        assert!(
            matches!(
                modules[0].delivery,
                Some(ModuleDelivery::ScheduleRun { run_id, schedule_id, .. })
                    if run_id == run.run_id && schedule_id == run.schedule_id
            ),
            "{:?}",
            modules[0].delivery
        );
        assert!(
            matches!(
                modules[1].delivery,
                Some(ModuleDelivery::Turn { turn_id: by, .. }) if by == turn_id
            ),
            "{:?}",
            modules[1].delivery
        );
    }

    /// Webhooks go out on Swage's outbound TLS: a peer offering only
    /// ML-KEM-1024 and serving only an ML-DSA-87 certificate, which a client
    /// on rustls's defaults cannot meet, is reached.
    #[tokio::test]
    async fn webhook_client_reaches_a_peer_only_swages_tls_meets() {
        use swage_outbound_tls::test_peer::rustls::NamedGroup;
        use swage_outbound_tls::test_peer::rustls::crypto::aws_lc_rs::{
            DEFAULT_CIPHER_SUITES, kx_group,
        };
        use swage_outbound_tls::test_peer::{self, Certificates};
        let (port, peer) = test_peer::serve_once(
            vec![kx_group::MLKEM1024],
            DEFAULT_CIPHER_SUITES.to_vec(),
            Certificates::ml_dsa_only(),
        )
        .await;
        let client = webhook_client(
            &test_peer::trusting(&[test_peer::ML_DSA_87_CA]),
            Duration::from_secs(10),
        )
        .unwrap();
        let answer = client
            .post(format!("https://localhost:{port}/"))
            .body("payload")
            .send()
            .await
            .expect("delivered")
            .text()
            .await
            .unwrap();
        assert_eq!(answer, "ok");
        let record = peer.await.unwrap();
        assert_eq!(record.group, Some(NamedGroup::MLKEM1024));
        assert_eq!(record.certificate, "ML-DSA-87");
    }

    #[tokio::test]
    async fn webhook_client_enforces_its_request_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // Accept the request but never produce an HTTP response. This
            // isolates the client's request deadline from connection errors.
            let (_connection, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        let client = webhook_client(
            &swage_outbound_tls::PeerTrust::machine_store(),
            Duration::from_millis(25),
        )
        .unwrap();

        let error = client
            .post(format!("http://{address}"))
            .body("payload")
            .send()
            .await
            .expect_err("a stalled webhook must time out");

        assert!(error.is_timeout(), "unexpected request error: {error}");
        server.abort();
    }

    #[tokio::test]
    async fn a_view_opened_on_a_channel_turn_is_given_the_turn_so_far() {
        let (state, session_id) = crate::test_support::make_state_with_tool_provider(
            crate::test_support::half_written_turn("echo"),
        )
        .await;
        let running = tokio::spawn({
            let state = state.clone();
            async move { run_channel_turn(&state, session_id, "Sort the entries".into(), &[]).await }
        });

        crate::test_support::open_half_written_turn(&state, session_id).await;
        crate::turn::cancel_turn(&state, session_id).await.unwrap();
        let _ = running.await.unwrap();
    }

    #[tokio::test]
    async fn channel_turn_receives_provider_visible_snapshot() {
        let (state, session_id) = make_state_with_session(vec![
            StreamChunk::Delta {
                content: "Channel answer".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ])
        .await;

        let ended = run_channel_turn(&state, session_id, "Channel hello".into(), &[])
            .await
            .expect("channel turn should complete");

        assert_eq!(
            ended.unwrap().assistant_response.as_deref(),
            Some("Channel answer")
        );
        let thread = state
            .storage
            .list_by_session(session_id)
            .await
            .expect("list session threads")
            .into_iter()
            .next()
            .expect("session should have a thread");
        let turn = state
            .storage
            .list_turns_by_thread(thread.id)
            .await
            .expect("list turns")
            .into_iter()
            .next()
            .expect("channel turn should be persisted");
        let snapshot = state
            .storage
            .get_snapshot(turn.id)
            .await
            .expect("get snapshot")
            .expect("channel turn should receive context snapshot");
        let parsed: serde_json::Value =
            serde_json::from_str(&snapshot).expect("snapshot should be JSON");
        let provider_request = &parsed["provider_visible"]["requests"][0];
        assert_eq!(provider_request["round"], serde_json::json!(1));
        assert!(
            provider_request["request"]["body"]["messages"].is_array(),
            "channel turn snapshot should include provider-visible messages"
        );
    }
}
