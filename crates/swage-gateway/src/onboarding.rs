use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use swage_core::GatewayError;
use swage_protocol::client::channel::{
    ChannelLinkCodeListResponse, ChannelLinkCodeResponse, CreateChannelLinkCodeRequest,
};
pub use swage_protocol::client::channel::{ChannelLinkListResponse, ChannelLinkResponse};
use swage_protocol::client::permission::{PermissionChoice, PermissionPreset};
use swage_storage::{
    ChannelLink, GateConfig, KeptUntil, LoginDetails, NewChannelLink, NewSchedule, NewSession,
    NewThread, NewWorkspaceAttachment, ScheduleCreator, ScheduleKind, ScheduleStatus,
    SessionPolicy,
    model::{Topic, TopicSlug},
};

use crate::{
    channel_gateway::{DeliveryTarget, ExternalChannelIntegration},
    config_change::RouteCaller,
    device::{DeviceResponse, RegisterDeviceRequest, register_remote_device},
    state::{AppState, PairingCodeRecord},
};

#[derive(Debug, Clone, Deserialize)]
pub struct CreateChannelLinkRequest {
    pub integration: String,
    pub account: String,
    pub conversation: String,
    pub topic_id: Option<Uuid>,
    pub agent_id: Option<String>,
    pub home_target: Option<DeliveryTarget>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateDevicePairingCodeRequest {
    pub expires_in_seconds: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DevicePairingCodeResponse {
    pub pairing_code: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RedeemDevicePairingRequest {
    pub pairing_code: String,
    pub device_id: String,
    pub label: Option<String>,
    #[serde(default = "default_attached_device_kind")]
    pub kind: String,
    pub shared_token_secret_ref: String,
    pub workspace_root: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayRecoveryBundle {
    pub version: u32,
    pub topics: Vec<RecoveryTopicRecord>,
    #[serde(default)]
    pub workspaces: Vec<RecoveryWorkspaceRecord>,
    pub sessions: Vec<RecoverySessionRecord>,
    pub secrets: Vec<RecoverySecretRecord>,
    pub channel_links: Vec<RecoveryChannelLinkRecord>,
    pub devices: Vec<RecoveryDeviceRecord>,
    pub schedules: Vec<RecoveryScheduleRecord>,
}

#[derive(Debug, Clone)]
pub struct RecoveryExportSnapshot {
    pub summary: RecoveryExportSummary,
    pub bundle: GatewayRecoveryBundle,
}

pub use swage_protocol::client::recovery::{RecoveryExportListResponse, RecoveryExportSummary};

#[derive(Debug, Clone, Deserialize)]
pub struct ImportGatewayRecoveryRequest {
    pub bundle: GatewayRecoveryBundle,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryTopicRecord {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub is_general: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryWorkspaceRecord {
    pub id: Uuid,
    pub topic_id: Uuid,
    pub label: String,
    pub path: String,
    pub permissions: Vec<String>,
    pub is_trusted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoverySessionRecord {
    pub id: Uuid,
    pub topic_id: Uuid,
    pub agent_id: String,
    pub metadata: Option<serde_json::Value>,
    pub active_workspace_attachment_id: Option<Uuid>,
    /// How the session runs; absent where it was never settled.
    #[serde(default)]
    pub permission_preset: Option<PermissionPreset>,
    #[serde(default)]
    pub ask_before_changes: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoverySecretRecord {
    pub id: Uuid,
    pub name: String,
    pub material_kind: String,
    pub owner_kind: String,
    pub backend_kind: String,
    pub scope_kind: String,
    pub scope_id: Option<String>,
    pub external_reference: Option<String>,
    pub metadata: serde_json::Value,
    pub status: String,
    pub managed_value: Option<String>,
    /// Absent from a bundle exported before a secret had any.
    #[serde(default)]
    pub details: LoginDetails,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryChannelLinkRecord {
    pub integration: String,
    pub account: String,
    pub conversation: String,
    pub topic_id: Uuid,
    pub agent_id: String,
    pub session_id: Option<Uuid>,
    pub home_target: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryDeviceRecord {
    pub device_id: String,
    pub label: Option<String>,
    pub kind: String,
    pub shared_token_secret_ref: String,
    pub workspace_root: String,
    #[serde(default)]
    pub workspace_roots: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryScheduleRecord {
    /// The schedule's id where it was exported from, which a secret kept until
    /// its last run names. Absent in a bundle exported before one could.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Uuid>,
    pub message: String,
    pub status: String,
    pub kind: String,
    pub expression: String,
    /// Absent from a bundle made before a schedule could have any.
    #[serde(
        default,
        skip_serializing_if = "swage_storage::ScheduleTerms::is_default"
    )]
    pub terms: swage_storage::ScheduleTerms,
    /// Topic/session ids inside the policy refer to the exporting gateway;
    /// import remaps them onto the freshly created rows.
    pub session_policy: SessionPolicy,
    pub creator: ScheduleCreator,
    pub delivery_routing: serde_json::Value,
    pub gate: Option<GateConfig>,
    /// Absent from a bundle made before schedules could run one.
    #[serde(default)]
    pub script: Option<swage_storage::ScheduleScript>,
    pub next_run_at: Option<DateTime<Utc>>,
    pub last_run_at: Option<DateTime<Utc>>,
    /// What the run that left the schedule could use, as it is stored; absent
    /// where a person made it.
    #[serde(default)]
    pub limits_handed_on: Option<serde_json::Value>,
    /// The work behind it, whose conversations its runs are no freer than.
    /// Its session ids are the exporting gateway's, as the policy's are.
    /// Absent where a person made it, and from an older bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_behind: Option<serde_json::Value>,
}

fn default_attached_device_kind() -> String {
    "attached_device".to_string()
}

fn map_channel_link_response(link: ChannelLink) -> ChannelLinkResponse {
    ChannelLinkResponse {
        integration: link.integration,
        account: link.account,
        conversation: link.conversation,
        topic_id: link.topic_id,
        agent_id: link.agent_id,
        session_id: link.session_id,
        home_target: link.home_target,
        linked_at: link.linked_at,
        updated_at: link.updated_at,
    }
}

pub async fn create_channel_link(
    state: &AppState,
    request: CreateChannelLinkRequest,
) -> Result<ChannelLinkResponse, GatewayError> {
    create_channel_link_with_code(state, request, None).await
}

pub(crate) async fn create_channel_link_with_code(
    state: &AppState,
    request: CreateChannelLinkRequest,
    code: Option<&str>,
) -> Result<ChannelLinkResponse, GatewayError> {
    create_channel_link_inner(
        state,
        request,
        code,
        None::<(Uuid, fn(Option<Uuid>) -> swage_storage::NewAuditEvent)>,
    )
    .await
}

pub(crate) async fn create_channel_link_for_pending_command(
    state: &AppState,
    request: CreateChannelLinkRequest,
    code: &str,
    command_id: Uuid,
    make_audit: impl FnOnce(Option<Uuid>) -> swage_storage::NewAuditEvent,
) -> Result<ChannelLinkResponse, GatewayError> {
    create_channel_link_inner(state, request, Some(code), Some((command_id, make_audit))).await
}

async fn create_channel_link_inner<F>(
    state: &AppState,
    request: CreateChannelLinkRequest,
    code: Option<&str>,
    command: Option<(Uuid, F)>,
) -> Result<ChannelLinkResponse, GatewayError>
where
    F: FnOnce(Option<Uuid>) -> swage_storage::NewAuditEvent,
{
    let integration: ExternalChannelIntegration = request
        .integration
        .trim()
        .parse()
        .map_err(GatewayError::ValidationError)?;
    if request.account.trim().is_empty() || request.conversation.trim().is_empty() {
        return Err(GatewayError::ValidationError(
            "channel account and conversation must not be empty".into(),
        ));
    }

    let topic =
        match request.topic_id {
            Some(topic_id) => state.topic_store.get(topic_id).await?.ok_or_else(|| {
                GatewayError::ValidationError(format!("topic {topic_id} not found"))
            })?,
            None => state.topic_store.general_scope().await?,
        };
    let agent_id = request.agent_id.unwrap_or_else(|| "gateway".to_string());
    let metadata = serde_json::json!({
        "channel_origin": {
            "integration": integration.as_metadata_value(),
            "account": request.account,
            "conversation": request.conversation
        }
    });
    let session = state
        .storage
        .create_session(NewSession {
            topic_id: topic.id,
            agent_id: agent_id.clone(),
            origin: swage_storage::SessionOrigin::Direct,
            metadata: Some(metadata),
            active_workspace_attachment_id: None,
        })
        .await?;
    state
        .storage
        .create(NewThread {
            session_id: session.id,
            agent_id: agent_id.clone(),
        })
        .await?;

    let input = NewChannelLink {
        integration: integration.as_metadata_value().to_string(),
        account: request.account,
        conversation: request.conversation,
        topic_id: topic.id,
        agent_id,
        session_id: Some(session.id),
        home_target: request
            .home_target
            .map(serde_json::to_value)
            .transpose()
            .map_err(|error| {
                GatewayError::ValidationError(format!(
                    "invalid channel home_target payload: {error}"
                ))
            })?,
    };
    let saved = match (code, command) {
        (Some(code), Some((command_id, make_audit))) => {
            let audit = make_audit(Some(session.id));
            state
                .storage
                .redeem_channel_link_code_for_command(command_id, code, input, audit)
                .await
        }
        (Some(code), None) => state.storage.redeem_channel_link_code(code, input).await,
        (None, _) => state.storage.upsert_channel_link(input).await.map(Some),
    };
    match saved {
        Ok(Some(link)) => Ok(map_channel_link_response(link)),
        other => {
            let error = match other {
                Err(error) => GatewayError::Storage(error),
                _ => GatewayError::ValidationError("link code is invalid or has expired".into()),
            };
            if let Err(cleanup) = state.storage.delete_session(session.id).await {
                return Err(GatewayError::ValidationError(format!(
                    "{error}; could not remove unlinked session: {cleanup}"
                )));
            }
            Err(error)
        }
    }
}

pub async fn list_channel_links(state: &AppState) -> Result<ChannelLinkListResponse, GatewayError> {
    let mut links = state.storage.list_channel_links().await?;
    links.sort_by(|left, right| {
        left.integration
            .cmp(&right.integration)
            .then(left.account.cmp(&right.account))
            .then(left.conversation.cmp(&right.conversation))
    });
    Ok(ChannelLinkListResponse {
        links: links.into_iter().map(map_channel_link_response).collect(),
    })
}

/// Issue a one-time code that links a messaging account, recorded against
/// `caller`: the person at a client, or an agent they granted `channel`.
///
/// Only Telegram redeems one, by the `/link` message the person sends to
/// the bot; a code for any other integration would link nothing, so it is
/// refused.
pub async fn create_channel_link_code(
    state: &AppState,
    request: CreateChannelLinkCodeRequest,
    caller: crate::config_change::ConfigChangeCaller<'_>,
) -> Result<ChannelLinkCodeResponse, GatewayError> {
    let (source, session_id) = caller.audit_fields();
    let integration = request.integration.as_metadata_value();
    if request.integration != ExternalChannelIntegration::Telegram {
        return Err(GatewayError::ValidationError(format!(
            "link codes are for 'telegram': nothing redeems one for '{integration}', whose chats \
             its own inbound route opens"
        )));
    }
    let expires_at = Utc::now() + Duration::hours(24);
    let link_code = Uuid::new_v4().to_string();
    state
        .storage
        .save_channel_link_code(swage_storage::model::ChannelLinkCode {
            code: link_code.clone(),
            integration: integration.into(),
            topic_id: request.topic_id,
            agent_id: request.agent_id,
            home_target: request
                .home_target
                .map(serde_json::to_value)
                .transpose()
                .map_err(|error| GatewayError::ValidationError(error.to_string()))?,
            expires_at,
        })
        .await?;
    let stored = state
        .storage
        .list_channel_link_codes()
        .await?
        .into_iter()
        .find(|code| code.code == link_code)
        .ok_or_else(|| GatewayError::ConfigError("issued channel link code is missing".into()))?;
    let mut snapshot = serde_json::to_value(&stored)
        .map_err(|error| GatewayError::ConfigError(error.to_string()))?;
    snapshot["code"] = serde_json::json!("[REDACTED]");
    crate::config_change::record_config_change(
        state,
        crate::config_change::ConfigChange {
            entity_kind: "channel_link_code",
            // The credential must not become the entity's public audit address.
            entity_id: &Uuid::new_v4().to_string(),
            action: "create_channel_link_code",
            source,
            session_id,
            summary: &format!("issued a {integration} channel link code"),
            prior_state: None,
            new_state: Some(snapshot),
        },
    )
    .await?;
    Ok(ChannelLinkCodeResponse {
        integration: integration.into(),
        link_code,
        expires_at,
        topic_id: stored.topic_id,
        agent_id: stored.agent_id,
        home_target: stored.home_target,
    })
}

pub async fn create_device_pairing_code(
    state: &AppState,
    request: CreateDevicePairingCodeRequest,
) -> Result<DevicePairingCodeResponse, GatewayError> {
    let expires_in_seconds = request.expires_in_seconds.unwrap_or(600);
    if expires_in_seconds <= 0 {
        return Err(GatewayError::ValidationError(
            "pairing expires_in_seconds must be positive".into(),
        ));
    }
    let expires_at = Utc::now() + Duration::seconds(expires_in_seconds);
    let pairing_code = Uuid::new_v4().to_string();
    state
        .pairing_codes
        .lock()
        .await
        .insert(pairing_code.clone(), PairingCodeRecord { expires_at });
    Ok(DevicePairingCodeResponse {
        pairing_code,
        expires_at,
    })
}

pub async fn redeem_device_pairing_code(
    state: &AppState,
    request: RedeemDevicePairingRequest,
) -> Result<DeviceResponse, GatewayError> {
    let mut pairing_codes = state.pairing_codes.lock().await;
    let record = pairing_codes.remove(&request.pairing_code).ok_or_else(|| {
        GatewayError::ValidationError("pairing code was not found or has already been used".into())
    })?;
    if record.expires_at < Utc::now() {
        return Err(GatewayError::ValidationError(
            "pairing code has expired".into(),
        ));
    }
    drop(pairing_codes);

    let device = register_remote_device(
        state,
        RegisterDeviceRequest {
            device_id: request.device_id,
            label: request.label,
            kind: request.kind,
            shared_token_secret_ref: request.shared_token_secret_ref,
            workspace_root: request.workspace_root,
            workspace_roots: vec![],
        },
    )
    .await?;
    Ok(crate::device::device_response(device))
}

/// Capture a recovery export and answer with its summary alone: what it
/// holds, counted, and the id it is downloaded by. The bundle carries every managed secret's value, so
/// whoever is answered this way never reads it.
pub async fn capture_gateway_recovery_export(
    state: &AppState,
    caller: &RouteCaller,
) -> Result<RecoveryExportSummary, GatewayError> {
    let bundle = gateway_recovery_bundle(state).await?;
    record_recovery_export(state, caller, bundle).await
}

/// What an export of the installation holds as it stands.
async fn gateway_recovery_bundle(state: &AppState) -> Result<GatewayRecoveryBundle, GatewayError> {
    let topics = state.topic_store.list_scopes().await?;
    let mut workspaces = Vec::new();
    let mut sessions = Vec::new();
    for topic in &topics {
        workspaces.extend(
            state
                .storage
                .list_workspace_attachments_by_topic(topic.id)
                .await?,
        );
        sessions.extend(state.storage.list_by_topic(topic.id).await?);
    }

    let channel_links = state.storage.list_channel_links().await?;
    let secrets = state.storage.list_secrets().await?;
    let devices = state.storage.list_devices().await?;
    let schedules = state.storage.list_schedules().await?;
    let mut behind_schedules = Vec::with_capacity(schedules.len());
    for schedule in &schedules {
        behind_schedules.push(crate::work_behind::exported(state, schedule).await?);
    }
    let client_topic_ids: HashMap<Uuid, Option<Uuid>> = topics
        .iter()
        .map(|topic| (topic.id, topic.client_topic_id()))
        .collect();

    let bundle = GatewayRecoveryBundle {
        version: 1,
        topics: topics
            .into_iter()
            .map(|topic| RecoveryTopicRecord {
                id: topic.id,
                name: topic.name,
                slug: topic.slug.to_string(),
                is_general: topic.is_general,
            })
            .collect(),
        workspaces: workspaces
            .into_iter()
            .map(|workspace| RecoveryWorkspaceRecord {
                id: workspace.id,
                topic_id: workspace.topic_id,
                label: workspace.label,
                path: workspace.path,
                permissions: workspace.permissions,
                is_trusted: workspace.is_trusted,
            })
            .collect(),
        sessions: sessions
            .into_iter()
            .map(|session| RecoverySessionRecord {
                id: session.id,
                topic_id: session.topic_id,
                agent_id: session.agent_id,
                metadata: session.metadata,
                active_workspace_attachment_id: session.active_workspace_attachment_id,
                permission_preset: session.permission_preset,
                ask_before_changes: session.ask_before_changes,
            })
            .collect(),
        secrets: {
            // One that has reached its end would come back into use where it
            // is imported, with its conversation or schedule there anew.
            let ended: HashSet<Uuid> = state
                .storage
                .ended_secrets(chrono::Utc::now())
                .await?
                .into_iter()
                .map(|secret| secret.id)
                .collect();
            let mut records = Vec::new();
            for secret in secrets
                .into_iter()
                .filter(|secret| !ended.contains(&secret.id))
            {
                let managed_value = if secret.backend_kind == "managed" {
                    state.storage.get_managed_secret_value(secret.id).await?
                } else {
                    None
                };
                records.push(RecoverySecretRecord {
                    id: secret.id,
                    name: secret.name,
                    material_kind: secret.material_kind,
                    owner_kind: secret.owner_kind,
                    backend_kind: secret.backend_kind,
                    scope_kind: secret.scope_kind,
                    scope_id: secret.scope_id,
                    external_reference: secret.external_reference,
                    metadata: secret.metadata,
                    status: secret.status,
                    managed_value,
                    details: secret.details,
                });
            }
            records
        },
        channel_links: channel_links
            .into_iter()
            .map(|link| RecoveryChannelLinkRecord {
                integration: link.integration,
                account: link.account,
                conversation: link.conversation,
                topic_id: link.topic_id,
                agent_id: link.agent_id,
                session_id: link.session_id,
                home_target: link.home_target,
            })
            .collect(),
        devices: devices
            .into_iter()
            .map(|device| RecoveryDeviceRecord {
                device_id: device.device_id,
                label: device.label,
                kind: device.kind,
                shared_token_secret_ref: device.shared_token,
                workspace_root: device.workspace_root,
                workspace_roots: device.workspace_roots,
            })
            .collect(),
        schedules: schedules
            .into_iter()
            .zip(behind_schedules)
            .map(|(schedule, work_behind)| RecoveryScheduleRecord {
                work_behind,
                id: Some(schedule.id),
                message: schedule.message,
                status: schedule.status.to_string(),
                kind: schedule.kind.to_string(),
                expression: schedule.expression,
                terms: schedule.terms,
                session_policy: match schedule.session_policy {
                    SessionPolicy::Fresh { topic_id, agent_id } => SessionPolicy::Fresh {
                        topic_id: *client_topic_ids
                            .get(&topic_id.expect("stored fresh policy has a scope id"))
                            .expect("stored fresh policy names an exported scope"),
                        agent_id,
                    },
                    continuation => continuation,
                },
                creator: schedule.creator,
                delivery_routing: schedule.delivery_routing,
                gate: schedule.gate,
                script: schedule.script,
                next_run_at: schedule.next_run_at,
                last_run_at: schedule.last_run_at,
                limits_handed_on: schedule.limits_handed_on,
            })
            .collect(),
    };
    Ok(bundle)
}

pub async fn list_gateway_recovery_exports(
    state: &AppState,
) -> Result<RecoveryExportListResponse, GatewayError> {
    let exports = state.recovery_exports.lock().await;
    Ok(RecoveryExportListResponse {
        exports: exports
            .iter()
            .rev()
            .map(|snapshot| snapshot.summary.clone())
            .collect(),
    })
}

pub async fn get_gateway_recovery_export(
    state: &AppState,
    export_id: Uuid,
) -> Result<GatewayRecoveryBundle, GatewayError> {
    let exports = state.recovery_exports.lock().await;
    exports
        .iter()
        .find(|snapshot| snapshot.summary.id == export_id)
        .map(|snapshot| snapshot.bundle.clone())
        .ok_or_else(|| {
            GatewayError::Storage(swage_core::StorageError::NotFound {
                entity: "recovery_export".to_string(),
                id: export_id.to_string(),
            })
        })
}

/// Keep `bundle` among this process's exports and answer with its summary.
/// Keep an export for download and record its capture as `caller`'s, by what
/// it counts and never by what it holds.
async fn record_recovery_export(
    state: &AppState,
    caller: &RouteCaller,
    bundle: GatewayRecoveryBundle,
) -> Result<RecoveryExportSummary, GatewayError> {
    let size_bytes = serde_json::to_vec(&bundle)
        .map_err(|error| GatewayError::ConfigError(format!("recovery export failed: {error}")))?
        .len();
    let summary = RecoveryExportSummary {
        id: Uuid::new_v4(),
        created_at: Utc::now(),
        size_bytes,
        topics: bundle.topics.len(),
        workspaces: bundle.workspaces.len(),
        sessions: bundle.sessions.len(),
        secrets: bundle.secrets.len(),
        channel_links: bundle.channel_links.len(),
        devices: bundle.devices.len(),
        schedules: bundle.schedules.len(),
    };

    crate::config_change::record_callers_change(
        state,
        caller,
        crate::config_change::Changed {
            entity_kind: swage_tool::configuration::RECOVERY_EXPORT.kind(),
            entity_id: summary.id,
            conversation: None,
        },
        "capture_gateway_recovery_export",
        "Captured a recovery export",
        None,
        Some(serde_json::to_value(&summary).map_err(|error| {
            GatewayError::ConfigError(format!("recovery export failed: {error}"))
        })?),
    )
    .await?;

    let mut exports = state.recovery_exports.lock().await;
    exports.push(RecoveryExportSnapshot {
        summary: summary.clone(),
        bundle,
    });
    if exports.len() > 20 {
        let stale_count = exports.len() - 20;
        exports.drain(..stale_count);
    }
    Ok(summary)
}

pub async fn import_gateway_recovery_bundle(
    state: &AppState,
    bundle: GatewayRecoveryBundle,
) -> Result<(), GatewayError> {
    ensure_fresh_import_target(state).await?;
    ensure_login_names_are_free(state, &bundle.secrets).await?;

    let mut topic_map = HashMap::new();
    for topic in bundle.topics {
        let topic_id = topic.id;
        let imported = import_topic(state, topic).await?;
        topic_map.insert(topic_id, imported.id);
    }

    for workspace in bundle.workspaces {
        state
            .storage
            .create_workspace_attachment(NewWorkspaceAttachment {
                topic_id: *topic_map.get(&workspace.topic_id).ok_or_else(|| {
                    GatewayError::ValidationError(format!(
                        "workspace referenced unknown topic {}",
                        workspace.topic_id
                    ))
                })?,
                label: workspace.label,
                path: workspace.path,
                permissions: workspace.permissions,
                is_trusted: workspace.is_trusted,
            })
            .await?;
    }

    let mut session_map = HashMap::new();
    for session in bundle.sessions {
        let imported = state
            .storage
            .create_session(NewSession {
                topic_id: *topic_map.get(&session.topic_id).ok_or_else(|| {
                    GatewayError::ValidationError(format!(
                        "session referenced unknown topic {}",
                        session.topic_id
                    ))
                })?,
                agent_id: session.agent_id.clone(),
                origin: swage_storage::SessionOrigin::Direct,
                metadata: session.metadata,
                active_workspace_attachment_id: None,
            })
            .await?;
        if let Some(preset) = session.permission_preset {
            let choice = PermissionChoice {
                preset,
                ask_before_changes: session.ask_before_changes,
            };
            state
                .storage
                .initialise_session_permission_preset(imported.id, choice)
                .await?;
        }
        state
            .storage
            .create(NewThread {
                session_id: imported.id,
                agent_id: session.agent_id,
            })
            .await?;
        session_map.insert(session.id, imported.id);
    }

    let schedule_map: HashMap<Uuid, Uuid> = bundle
        .schedules
        .iter()
        .filter_map(|schedule| Some((schedule.id?, Uuid::new_v4())))
        .collect();

    // A login whose schedule is not there has reached its end, and is removed
    // for it. So one kept until a schedule ends is told so once the schedule
    // is stored. Until then it ends an hour from now, so that an import that
    // stops part-way leaves none with no end. The secrets are stored first,
    // for a schedule already due. One whose end has come since the export was
    // made is left out, as it would be gone from here by now.
    let mut kept_for_a_schedule = Vec::new();
    for secret in bundle.secrets {
        let details = with_imported_end(secret.details, &session_map, &schedule_map);
        let mut stored_details = details.clone();
        match details.kept_until {
            Some(KeptUntil::Schedule { schedule_id })
                if schedule_map
                    .values()
                    .any(|imported| *imported == schedule_id) =>
            {
                stored_details.kept_until = Some(KeptUntil::Date {
                    at: chrono::Utc::now() + chrono::Duration::hours(1),
                });
                kept_for_a_schedule.push((schedule_id, secret.id, secret.name.clone(), details));
            }
            Some(end)
                if state
                    .storage
                    .is_over(end.clone(), chrono::Utc::now())
                    .await? =>
            {
                tracing::info!(secret = %secret.id, "a login had reached its end since the recovery export was made, so it was left out of the import");
                continue;
            }
            _ => {}
        }
        let imported = swage_storage::NewSecretRecord {
            id: secret.id,
            name: secret.name,
            material_kind: secret.material_kind,
            // A bundle is a file the person brings, so its word that a
            // secret is an agent's is not the gateway's own.
            owner_kind: if secret.owner_kind == crate::secret::AGENT_OWNER {
                crate::secret::PERSON_OWNER.into()
            } else {
                secret.owner_kind
            },
            backend_kind: secret.backend_kind,
            scope_kind: secret.scope_kind,
            scope_id: secret.scope_id,
            external_reference: secret.external_reference,
            metadata: secret.metadata,
            value: secret.managed_value,
            details: stored_details,
        };
        state.secret_manager.note_imported_entry(&imported).await?;
        state.secret_manager.store_secret(imported).await?;
        if secret.status == "revoked" {
            state.storage.revoke_secret(secret.id).await?;
        }
    }
    state.secret_manager.refresh_registered_values().await;

    for link in bundle.channel_links {
        state
            .storage
            .upsert_channel_link(NewChannelLink {
                integration: link.integration,
                account: link.account,
                conversation: link.conversation,
                topic_id: *topic_map.get(&link.topic_id).ok_or_else(|| {
                    GatewayError::ValidationError(format!(
                        "channel link referenced unknown topic {}",
                        link.topic_id
                    ))
                })?,
                agent_id: link.agent_id,
                session_id: link
                    .session_id
                    .and_then(|session_id| session_map.get(&session_id).copied()),
                home_target: link.home_target,
            })
            .await?;
    }

    for device in bundle.devices {
        register_remote_device(
            state,
            RegisterDeviceRequest {
                device_id: device.device_id,
                label: device.label,
                kind: device.kind,
                shared_token_secret_ref: device.shared_token_secret_ref,
                workspace_root: device.workspace_root,
                workspace_roots: device.workspace_roots,
            },
        )
        .await?;
    }

    for schedule in bundle.schedules {
        // The policy's topic/session ids belong to the exporting gateway;
        // remap them onto the rows this import just created.
        let session_policy = match schedule.session_policy {
            SessionPolicy::Fresh { topic_id, agent_id } => SessionPolicy::Fresh {
                topic_id: Some(match topic_id {
                    Some(topic_id) => *topic_map.get(&topic_id).ok_or_else(|| {
                        GatewayError::ValidationError(format!(
                            "schedule referenced unknown topic {topic_id}"
                        ))
                    })?,
                    None => state.topic_store.general_scope().await?.id,
                }),
                agent_id,
            },
            SessionPolicy::Continuation { session_id } => SessionPolicy::Continuation {
                session_id: *session_map.get(&session_id).ok_or_else(|| {
                    GatewayError::ValidationError(format!(
                        "schedule referenced unknown session {session_id}"
                    ))
                })?,
            },
        };
        let imported = NewSchedule {
            id: schedule
                .id
                .and_then(|exported| schedule_map.get(&exported).copied())
                .unwrap_or_else(Uuid::new_v4),
            message: schedule.message,
            status: parse_recovery_value::<ScheduleStatus>(&schedule.status)?,
            kind: parse_recovery_value::<ScheduleKind>(&schedule.kind)?,
            expression: schedule.expression,
            terms: schedule.terms,
            session_policy,
            creator: schedule.creator,
            delivery_routing: schedule.delivery_routing,
            gate: schedule.gate,
            script: schedule.script,
            next_run_at: schedule.next_run_at,
            last_run_at: schedule.last_run_at,
            limits_handed_on: schedule.limits_handed_on,
        };
        let schedule_id = imported.id;
        if let Some(exported) = schedule.work_behind {
            crate::work_behind::keep_imported(state, schedule_id, exported, &session_map).await?;
        }
        let summary = format!(
            "imported schedule '{}' from a recovery bundle",
            imported.message
        );
        // Restores write the exported row verbatim (validated by its origin
        // gateway, ids remapped above) — the service create path would
        // re-resolve and re-arm it, changing what was exported. The record
        // still reads the stored state back like every other mutation.
        state.storage.create_schedule(imported).await?;
        crate::schedule::notify_schedules_changed(state);
        for (_, id, name, details) in
            kept_for_a_schedule.extract_if(.., |(kept_for, ..)| *kept_for == schedule_id)
        {
            state
                .storage
                .set_secret_details(
                    id,
                    name,
                    details,
                    crate::config_change::ConfigChangeCaller::OPERATOR_HTTP.secret_change_maker(),
                )
                .await?;
        }
        let new_state = crate::schedule::schedule_snapshot(state, schedule_id).await?;
        // An import is a configuration change like any other: recorded, or
        // the whole import fails rather than leaving silent rows.
        crate::config_change::record_config_change(
            state,
            crate::config_change::ConfigChange {
                entity_kind: "schedule",
                entity_id: &schedule_id.to_string(),
                action: "import_schedule",
                source: "recovery_bundle_import",
                session_id: None,
                summary: &summary,
                prior_state: None,
                new_state,
            },
        )
        .await?;
    }
    Ok(())
}

/// What is kept with an exported secret, its end named by the conversation or
/// schedule this import makes of the one it named. One the bundle has none of
/// was already gone, so the secret has reached its end.
fn with_imported_end(
    mut details: LoginDetails,
    sessions: &HashMap<Uuid, Uuid>,
    schedules: &HashMap<Uuid, Uuid>,
) -> LoginDetails {
    match &mut details.kept_until {
        Some(KeptUntil::Conversation { session_id }) => {
            *session_id = sessions.get(session_id).copied().unwrap_or(*session_id);
        }
        Some(KeptUntil::Schedule { schedule_id }) => {
            *schedule_id = schedules.get(schedule_id).copied().unwrap_or(*schedule_id);
        }
        Some(KeptUntil::Date { .. }) | None => {}
    }
    details
}

async fn ensure_fresh_import_target(state: &AppState) -> Result<(), GatewayError> {
    let scopes = state.topic_store.list_scopes().await?;
    let has_topics = scopes.iter().any(|topic| !topic.is_general);
    let general = state.topic_store.general_scope().await?;
    let has_sessions = !state.storage.list_by_topic(general.id).await?.is_empty();
    if has_topics
        || has_sessions
        || !state.storage.list_channel_links().await?.is_empty()
        || !state.storage.list_devices().await?.is_empty()
        || !state.storage.list_schedules().await?.is_empty()
    {
        return Err(GatewayError::ValidationError(
            "gateway recovery import requires a fresh instance".into(),
        ));
    }
    Ok(())
}

/// A program asks for a login by its name, so one that is here already keeps
/// its name to itself.
async fn ensure_login_names_are_free(
    state: &AppState,
    brought: &[RecoverySecretRecord],
) -> Result<(), GatewayError> {
    let here = state.storage.list_secrets().await?;
    let taken = brought
        .iter()
        .filter(|secret| crate::secret::presented_by_swage(&secret.material_kind).is_none())
        .find(|secret| {
            here.iter().any(|login| {
                crate::secret::is_login(login)
                    && crate::secret::same_login_name(&login.name, &secret.name)
            })
        });
    match taken {
        Some(secret) => Err(GatewayError::ValidationError(format!(
            "A login called \"{}\" is already stored here, and the export brings one of that \
             name. Give the one here another name in Settings, under Logins, or remove it, and \
             import again. Nothing was imported.",
            secret.name
        ))),
        None => Ok(()),
    }
}

async fn import_topic(state: &AppState, topic: RecoveryTopicRecord) -> Result<Topic, GatewayError> {
    let slug = TopicSlug::new(topic.slug).map_err(GatewayError::ValidationError)?;
    if topic.is_general {
        let general = state.topic_store.general_scope().await?;
        state
            .topic_store
            .update(general.id, Some(topic.name), None, Some(slug), None)
            .await
            .map_err(Into::into)
    } else {
        state
            .topic_store
            .create(swage_storage::NewTopic {
                name: topic.name,
                slug,
            })
            .await
            .map_err(Into::into)
    }
}

fn parse_recovery_value<T>(value: &str) -> Result<T, GatewayError>
where
    T: std::str::FromStr<Err = String>,
{
    value.parse().map_err(GatewayError::ValidationError)
}

/// Read unredeemed codes without issuing or invalidating a link.
pub async fn list_channel_link_codes(
    state: &AppState,
) -> Result<ChannelLinkCodeListResponse, GatewayError> {
    Ok(ChannelLinkCodeListResponse(
        state
            .storage
            .list_channel_link_codes()
            .await?
            .into_iter()
            .map(|code| ChannelLinkCodeResponse {
                integration: code.integration,
                link_code: code.code,
                expires_at: code.expires_at,
                topic_id: code.topic_id,
                agent_id: code.agent_id,
                home_target: code.home_target,
            })
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use swage_storage::{AuditStore, SqliteStorage};

    /// The clean-up of ended logins can run at any moment of an import. An
    /// import that stops at a schedule shows the store as it stood then.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_login_kept_for_a_schedule_is_not_ended_before_the_schedule_is_imported() {
        let _env = crate::secret::tests::with_secret_env().await;
        for stops_at_the_schedule in [true, false] {
            let storage = Arc::new(SqliteStorage::in_memory().unwrap());
            let state = AppState::for_test(
                storage.clone(),
                storage.clone(),
                Arc::new(crate::test_support::MockProvider::new(vec![])),
                Default::default(),
                crate::tool::ToolDispatcher::allow_all(vec![]),
                None,
            );
            let (exported, login) = (Uuid::new_v4(), Uuid::new_v4());
            let bundle = serde_json::from_value(serde_json::json!({
                "version": 1,
                "topics": [],
                "sessions": [],
                "secrets": [{
                    "id": login,
                    "name": "mail",
                    "material_kind": "password",
                    "owner_kind": "operator",
                    "backend_kind": "managed",
                    "scope_kind": "global",
                    "scope_id": null,
                    "external_reference": null,
                    "metadata": {},
                    "status": "active",
                    "managed_value": "the-password",
                    "details": { "kept_until": { "kind": "schedule", "schedule_id": exported } },
                }],
                "channel_links": [],
                "devices": [],
                "schedules": [{
                    "id": exported,
                    "message": "send the report",
                    "status": "active",
                    "kind": "interval",
                    "expression": "every 5 minutes",
                    "session_policy": {
                        "policy": "fresh",
                        "topic_id": stops_at_the_schedule.then(Uuid::new_v4),
                        "agent_id": "gateway",
                    },
                    "creator": { "kind": "user" },
                    "delivery_routing": {},
                    "gate": null,
                    "next_run_at": null,
                    "last_run_at": null,
                }],
            }))
            .unwrap();

            let imported = import_gateway_recovery_bundle(&state, bundle).await;
            assert_eq!(imported.is_err(), stops_at_the_schedule, "{imported:?}");
            state.secret_manager.remove_ended().await.unwrap();
            let kept = state.storage.get_secret(login).await.unwrap().unwrap();
            let schedules = state.storage.list_schedules().await.unwrap();
            match (kept.details.kept_until, schedules.first()) {
                (Some(KeptUntil::Schedule { schedule_id }), Some(schedule)) => {
                    assert_eq!(schedule_id, schedule.id);
                }
                // The schedule never came, and the login still ends.
                (Some(KeptUntil::Date { .. }), None) => {}
                other => panic!("{other:?}"),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_schedule_keeps_its_clock_and_its_count_through_a_recovery_bundle() {
        let _env = crate::secret::tests::with_secret_env().await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            Default::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let schedule = serde_json::json!({
            "id": Uuid::new_v4(),
            "message": "send the report",
            "status": "active",
            "kind": "cron",
            "expression": "0 0 9 * * *",
            "session_policy": { "policy": "fresh", "topic_id": null, "agent_id": "gateway" },
            "creator": { "kind": "user" },
            "delivery_routing": {},
            "gate": null,
            "next_run_at": null,
            "last_run_at": null,
        });
        let mut counted = schedule.clone();
        counted["id"] = serde_json::json!(Uuid::new_v4());
        counted["terms"] =
            serde_json::json!({ "time_zone": "Europe/London", "times": 5, "times_left": 3 });
        let bundle = serde_json::from_value(serde_json::json!({
            "version": 1,
            "topics": [],
            "sessions": [],
            "secrets": [],
            "channel_links": [],
            "devices": [],
            // The first is as a bundle made before schedules had either.
            "schedules": [schedule, counted],
        }))
        .unwrap();
        import_gateway_recovery_bundle(&state, bundle)
            .await
            .unwrap();

        let exported = gateway_recovery_bundle(&state).await.unwrap().schedules;
        assert_eq!(exported.len(), 2);
        for terms in [
            swage_storage::ScheduleTerms::default(),
            swage_storage::ScheduleTerms {
                time_zone: Some("Europe/London".into()),
                times: Some(5),
                times_left: Some(3),
            },
        ] {
            assert!(exported.iter().any(|schedule| schedule.terms == terms));
        }
    }

    /// The gateway it is brought into has its conversation anew, and open.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_login_that_has_ended_is_not_in_a_recovery_bundle() {
        let _env = crate::secret::tests::with_secret_env().await;
        let (state, session_id) = crate::test_support::make_state_with_session(Vec::new()).await;
        let store = async |name: &str, kept_until| {
            state
                .secret_manager
                .store_secret(swage_storage::NewSecretRecord {
                    id: Uuid::new_v4(),
                    name: name.into(),
                    material_kind: "password".into(),
                    owner_kind: "operator".into(),
                    backend_kind: "managed".into(),
                    scope_kind: "global".into(),
                    scope_id: None,
                    external_reference: None,
                    metadata: serde_json::json!({}),
                    value: Some("the-password".into()),
                    details: LoginDetails {
                        kept_until,
                        ..LoginDetails::default()
                    },
                })
                .await
                .unwrap();
        };
        store("always", None).await;
        store("mail", Some(KeptUntil::Conversation { session_id })).await;
        let exported = async || {
            let mut names = gateway_recovery_bundle(&state)
                .await
                .unwrap()
                .secrets
                .into_iter()
                .map(|secret| secret.name)
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        assert_eq!(exported().await, ["always", "mail"]);
        state
            .storage
            .archive_inactive_sessions(chrono::Utc::now() + chrono::Duration::hours(1), &[])
            .await
            .unwrap();
        assert_eq!(exported().await, ["always"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn issuing_channel_codes_records_scope_without_the_credential() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            Default::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let topic = Uuid::new_v4();
        let issued = create_channel_link_code(
            &state,
            CreateChannelLinkCodeRequest {
                integration: ExternalChannelIntegration::Telegram,
                topic_id: Some(topic),
                agent_id: Some("assistant".into()),
                home_target: None,
            },
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .unwrap();
        let events = storage.list_audit_events().await.unwrap();
        assert_eq!(
            events.len(),
            1,
            "issuing a code must record exactly one audit event"
        );
        let event = &events[0];
        assert_eq!(event.event_kind, "configuration_change");
        assert_eq!(event.metadata["action"], "create_channel_link_code");
        let snapshot = &event.metadata["new_state"];
        assert_eq!(snapshot["integration"], "telegram");
        assert_eq!(snapshot["topic_id"], topic.to_string());
        assert_eq!(snapshot["agent_id"], "assistant");
        assert_eq!(snapshot["code"], "[REDACTED]");
        assert!(
            !serde_json::to_string(event)
                .unwrap()
                .contains(&issued.link_code)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_channel_code_is_issued_and_listed_only_for_an_integration_that_redeems_it() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            storage.clone(),
            storage,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            Default::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let request = |integration| CreateChannelLinkCodeRequest {
            integration,
            topic_id: None,
            agent_id: None,
            home_target: None,
        };
        let issued = create_channel_link_code(
            &state,
            request(ExternalChannelIntegration::Telegram),
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .unwrap();
        assert_eq!(issued.integration, "telegram");
        for unredeemed in [
            ExternalChannelIntegration::DevDm,
            ExternalChannelIntegration::DevThread,
        ] {
            let refused = create_channel_link_code(
                &state,
                request(unredeemed.clone()),
                crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
            )
            .await
            .expect_err("nothing redeems such a code");
            assert!(
                refused.to_string().contains(unredeemed.as_metadata_value()),
                "{refused}"
            );
        }
        let listed = list_channel_link_codes(&state).await.unwrap();
        assert_eq!(listed.0.len(), 1);
        assert_eq!(listed.0[0].link_code, issued.link_code);
        assert_eq!(listed.0[0].integration, "telegram");
    }

    /// A gateway with nothing in it, to import into.
    fn fresh() -> (AppState, Arc<SqliteStorage>) {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            Default::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        (state, storage)
    }

    fn exported_login(name: &str, kept_until: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "id": Uuid::new_v4(),
            "name": name,
            "material_kind": "password",
            "owner_kind": "operator",
            "backend_kind": "managed",
            "scope_kind": "global",
            "scope_id": null,
            "external_reference": null,
            "metadata": {},
            "status": "active",
            "managed_value": "the-password",
            "details": { "kept_until": kept_until },
        })
    }

    fn exported_schedule(id: Uuid, message: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "message": message,
            "status": "active",
            "kind": "interval",
            "expression": "every 5 minutes",
            "session_policy": { "policy": "fresh", "topic_id": null, "agent_id": "gateway" },
            "creator": { "kind": "user" },
            "delivery_routing": {},
            "gate": null,
            "next_run_at": null,
            "last_run_at": null,
        })
    }

    fn bundle_of(
        secrets: Vec<serde_json::Value>,
        schedules: Vec<serde_json::Value>,
    ) -> GatewayRecoveryBundle {
        serde_json::from_value(serde_json::json!({
            "version": 1, "topics": [], "sessions": [], "secrets": secrets,
            "channel_links": [], "devices": [], "schedules": schedules,
        }))
        .unwrap()
    }

    async fn names_of(state: &AppState) -> Vec<String> {
        let mut names: Vec<_> = state
            .storage
            .list_secrets()
            .await
            .unwrap()
            .into_iter()
            .map(|secret| secret.name)
            .collect();
        names.sort();
        names
    }

    /// A backup is brought back long after it was made.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_login_that_ended_since_the_export_is_left_out_and_the_rest_imported() {
        let _env = crate::secret::tests::with_secret_env().await;
        let (state, _) = fresh();
        let past = serde_json::json!({ "kind": "date", "at": "2026-01-01T00:00:00Z" });
        let gone = serde_json::json!({ "kind": "conversation", "session_id": Uuid::new_v4() });
        let bundle = bundle_of(
            vec![
                exported_login("ended", past),
                exported_login("its conversation is gone", gone),
                exported_login("mail", serde_json::Value::Null),
            ],
            vec![exported_schedule(Uuid::new_v4(), "send the report")],
        );
        import_gateway_recovery_bundle(&state, bundle)
            .await
            .unwrap();
        assert_eq!(names_of(&state).await, ["mail"]);
        assert_eq!(state.storage.list_schedules().await.unwrap().len(), 1);
    }

    /// A schedule that was imported runs, so what it signs in with stays,
    /// though the import went no further.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_schedule_imported_before_an_interruption_keeps_its_login() {
        let _env = crate::secret::tests::with_secret_env().await;
        let (state, storage) = fresh();
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        let kept_for = |id| serde_json::json!({ "kind": "schedule", "schedule_id": id });
        let bundle = bundle_of(
            vec![
                exported_login("of the first", kept_for(first)),
                exported_login("of the second", kept_for(second)),
            ],
            vec![
                exported_schedule(first, "first"),
                exported_schedule(second, "second"),
            ],
        );
        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER interrupted BEFORE INSERT ON schedules
                     WHEN NEW.message = 'second' BEGIN SELECT RAISE(ABORT, 'no'); END;",
                )
            })
            .await
            .unwrap();
        let mut signals = state.broadcast.subscribe();
        import_gateway_recovery_bundle(&state, bundle)
            .await
            .unwrap_err();
        assert!(
            std::iter::from_fn(|| signals.try_recv().ok()).any(|event| matches!(
                event,
                swage_protocol::client::websocket::ServerEvent::SchedulesChanged
            ))
        );
        let schedule = state.storage.list_schedules().await.unwrap()[0].id;
        for login in state.storage.list_secrets().await.unwrap() {
            match (login.name.as_str(), login.details.kept_until) {
                ("of the first", Some(KeptUntil::Schedule { schedule_id })) => {
                    assert_eq!(schedule_id, schedule);
                }
                ("of the second", Some(KeptUntil::Date { .. })) => {}
                other => panic!("{other:?}"),
            }
        }
    }

    /// The person is told where a value was left behind, as they are of a
    /// login stored on this gateway.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_imported_login_that_cannot_be_removed_from_its_store_is_told_of() {
        let _env = crate::secret::tests::with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        let file = format!("'{}/'$SWAGE_LOGIN_ID", root.path().display());
        let store = swage_protocol::client::runtime_settings::LoginsConfig {
            save_command: format!("cat > {file}"),
            read_command: format!("cat {file}"),
            remove_command: format!("[ -e '{}/open' ] && rm {file}", root.path().display()),
        };
        let (from, _) = fresh();
        let mail = crate::secret::SecretManager::new(from.storage.clone())
            .storing_in(&store)
            .create_secret(crate::secret::CreateSecretRequest {
                name: "mail".into(),
                material_kind: "password".into(),
                owner_kind: "operator".into(),
                backend_kind: "managed".into(),
                scope_kind: "global".into(),
                scope_id: None,
                metadata: None,
                value: Some("the-password".into()),
                external_reference: None,
                details: Default::default(),
            })
            .await
            .unwrap();
        let bundle = gateway_recovery_bundle(&from).await.unwrap();

        let (state, _) = fresh();
        import_gateway_recovery_bundle(&state, bundle)
            .await
            .unwrap();
        let secrets = crate::secret::SecretManager::new(state.storage.clone()).storing_in(&store);
        assert!(secrets.list_secrets().await.unwrap().problems.is_empty());
        secrets.remove_secret(mail.id).await.unwrap();
        let problems = secrets.list_secrets().await.unwrap().problems;
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].detail.contains(&mail.id.to_string()));
    }

    /// A program asks for a login by its name, so a name goes on finding one.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_import_brings_no_second_login_of_a_name() {
        let _env = crate::secret::tests::with_secret_env().await;
        let (state, _) = fresh();
        let here = bundle_of(
            vec![exported_login("Mail", serde_json::Value::Null)],
            vec![],
        );
        import_gateway_recovery_bundle(&state, here).await.unwrap();
        let bundle = bundle_of(
            vec![
                exported_login("bank", serde_json::Value::Null),
                exported_login("mail", serde_json::Value::Null),
            ],
            vec![],
        );
        let refused = import_gateway_recovery_bundle(&state, bundle)
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("\"mail\""), "{refused}");
        assert_eq!(names_of(&state).await, ["Mail"], "nothing was imported");
    }
}
