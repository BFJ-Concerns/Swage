//! Contract exposed to external channel integrations.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use crate::client::delivery::{DeliveryRoutingRequest, DeliveryTarget};

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct RecordedDelivery {
    pub session_id: Uuid,
    pub run_id: Option<Uuid>,
    pub turn_id: Option<Uuid>,
    pub target: DeliveryTarget,
    /// The recorded outcome. An uncertain delivery may have arrived.
    pub status: String,
    pub content: String,
    pub delivered_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ChannelInboundResponse {
    pub queued: Option<crate::client::conversation::QueuedMessageView>,
    pub session_id: Uuid,
    /// Successful routes, including development channels that take no messages.
    pub delivered_to: Vec<DeliveryTarget>,
    /// These destinations may already have the reply. Check before resending.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub uncertain_to: Vec<DeliveryTarget>,
    /// Definite failures alongside a confirmed or unconfirmed delivery.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub failed_to: Vec<DeliveryTarget>,
    /// What was sent: the agent's answer, or word that none came and why.
    /// Empty where nothing was sent yet, as for a queued message.
    pub response: String,
    /// Whether `response` is the agent's answer.
    pub answered: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct DevDmInboundRequest {
    pub account: String,
    pub user_id: String,
    pub text: String,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub routing: DeliveryRoutingRequest,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct DevThreadInboundRequest {
    pub account: String,
    pub channel_id: String,
    pub thread_id: String,
    pub text: String,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub routing: DeliveryRoutingRequest,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct DeliveryLogQuery {
    pub session_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct DeliveryLogResponse {
    pub deliveries: Vec<RecordedDelivery>,
}

/// Chat replies that went out without confirmation, with the latest
/// destination so the operator can check there before sending again.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
pub struct UncertainReplies {
    pub count: usize,
    pub latest_at: DateTime<Utc>,
    pub conversation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ChannelStatusResponse {
    pub integration: String,
    /// `polling` where messages are being read from the service, `degraded`
    /// where they cannot be, and otherwise `active` once the integration has
    /// carried a message and `idle` before.
    pub status: String,
    pub route_count: usize,
    pub delivery_count: usize,
    pub last_delivery_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncertain_replies: Option<UncertainReplies>,
    /// Why messages are not being read from the service, while they are not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ChannelStatusListResponse {
    pub channels: Vec<ChannelStatusResponse>,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ChannelSurface {
    dm_inbound: DevDmInboundRequest,
    thread_inbound: DevThreadInboundRequest,
    inbound_response: ChannelInboundResponse,
    delivery_log_query: DeliveryLogQuery,
    delivery_log: DeliveryLogResponse,
    status: ChannelStatusListResponse,
}
