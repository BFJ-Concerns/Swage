//! Security settings read and written per scope — the install, or one
//! topic — through the settings surface (C69).
//!
//! Every shipped security check is on by default. A scope relaxes a check by
//! setting it in its own `config.toml`: the install's at the data root, a
//! topic's in its data directory, the same files the config cascade reads.
//! What a session in a scope runs under is the cascade's result, so a topic
//! that says nothing inherits the install's choice, and the install inherits
//! the shipped default. Reading a scope returns all three views at once —
//! the effective checks, the scope's own overrides, and each check standing
//! below the shipped default with the scope that relaxed it — so the topic
//! settings page, the install's Settings and a session's view all say the
//! same thing from the same reading.
//!
//! A write updates only the supplied security overrides. One that changes a
//! scope's overrides is recorded once in the audit trail with the prior and
//! new readings, its summary naming which way it moved each check: relaxed,
//! relaxed further, relaxed differently, partly restored, restored, or — for
//! the approval prompts, a list the person can lengthen past the shipped
//! default — tightened. The approval prompts' direction comes from the tools
//! a turn would ask about before and after, bundles expanded. A write that
//! changes nothing records nothing. A scope's file can also be edited by
//! hand: each turn compares the scopes it runs under with what was last
//! recorded for them — the install on the checks in force, which take its
//! file's edits at restart, a topic on what its own file holds — and records
//! a difference once, the same kind of record with the file as its source. These records are the ones a relaxation
//! leaves: a turn run under it records only its own isolation. A write takes
//! effect for the next turn: the install's active configuration is updated
//! in place, and a topic's file is read by every turn that runs under it.
//! No write here touches tool grants: the allow and deny lists are the
//! security model, not a relaxable check.

use std::path::{Path, PathBuf};

use swage_config::RESERVED_WORKFLOW_AGENT_ID;
use swage_core::ScopeLocation;
use swage_protocol::client::access::AccessGateMode;
use swage_protocol::client::security_settings::{
    EffectiveSecurityChecks, RelaxedCheck, SaveSecuritySettingsRequest, SecurityCheck,
    SecurityOverrides, SecuritySettingsResponse, SettingsScope,
};
use swage_protocol::client::settings::RequireApprovalEntry;

use crate::config_change::{ConfigChange, record_config_change};
use crate::error::ApiError;
use crate::state::AppState;

/// Read a scope's security settings: effective, its own overrides, and what
/// stands relaxed.
pub async fn read_security_settings(
    state: &AppState,
    scope: SettingsScope,
) -> Result<SecuritySettingsResponse, ApiError> {
    let resolved = ResolvedScope::resolve(state, &scope).await?;
    resolved.read(state).await
}

/// Update a scope's supplied security overrides, record the change when
/// there is one, and return the scope as it now reads.
pub async fn save_security_settings(
    state: &AppState,
    scope: SettingsScope,
    request: SaveSecuritySettingsRequest,
) -> Result<SecuritySettingsResponse, ApiError> {
    let resolved = ResolvedScope::resolve(state, &scope).await?;
    validate_overrides(&scope, &request)?;
    let _config_update = state.config_updates.lock().await;
    let (prior, prior_gated) = resolved.reading(state).await?;

    let mut partial = read_partial(&resolved.config_path).await?;
    apply_overrides(&mut partial, &request)?;
    write_partial(&resolved.config_path, &partial).await?;

    if resolved.scope == SettingsScope::Install {
        apply_to_active_config(state, &partial);
    }

    let (current, current_gated) = resolved.reading(state).await?;
    let prior_overrides = serde_json::to_value(&prior.overrides).map_err(snapshot_error)?;
    if serde_json::to_value(&current.overrides).map_err(snapshot_error)? == prior_overrides {
        return Ok(current);
    }
    record_config_change(
        state,
        ConfigChange {
            entity_kind: "security_settings",
            entity_id: &resolved.entity_id(),
            action: "save_security_settings",
            source: "operator_http",
            session_id: None,
            summary: &format!(
                "security settings saved for {}: {}",
                resolved.describe(),
                describe_change(&prior, &prior_gated, &current, &current_gated)
            ),
            prior_state: Some(serde_json::to_value(&prior).map_err(snapshot_error)?),
            new_state: Some(serde_json::to_value(&current).map_err(snapshot_error)?),
        },
    )
    .await?;
    Ok(current)
}

/// Record, once, a change to a turn's scopes that the audit trail does not
/// yet hold: a `config.toml` edited by hand rather than saved here. The
/// install is compared always, and the turn's topic when it has settings of
/// its own. The install is compared on the checks in force and a topic on
/// its own overrides — what its file holds — each with the last record for
/// it, or, with none, with the reading it had before its file held anything;
/// so a topic inheriting the install's settings adds nothing, and a save
/// made here is not recorded twice. A difference is recorded as a save is,
/// its summary naming the way each check moved from the last reading.
pub(crate) async fn record_relaxations_set_in_files(
    state: &AppState,
    topic_id: Option<uuid::Uuid>,
) -> Result<(), swage_core::GatewayError> {
    let mut scopes = vec![SettingsScope::Install];
    if let Some(topic_id) = topic_id {
        let topic = state.topic_store.get(topic_id).await?;
        if topic.is_some_and(|topic| !topic.is_general) {
            scopes.push(SettingsScope::Topic { topic_id });
        }
    }
    let _config_update = state.config_updates.lock().await;
    for scope in scopes {
        record_file_change(state, &scope)
            .await
            .map_err(|error| swage_core::GatewayError::ConfigError(error.to_string()))?;
    }
    Ok(())
}

async fn record_file_change(state: &AppState, scope: &SettingsScope) -> Result<(), ApiError> {
    let resolved = ResolvedScope::resolve(state, scope).await?;
    // A scope whose settings do not read here — an install file mistyped
    // while the gateway runs, not in force until a restart that reports it,
    // or a topic leaning on an agent's catalogue that this reading leaves
    // out — is left for a turn that can read it: the turn runs on the
    // configuration it resolved for itself, and only a record that cannot
    // be written stops it.
    let (current, current_gated) = match resolved.reading(state).await {
        Ok(reading) => reading,
        Err(error) => {
            tracing::warn!(%error, scope = %resolved.describe(), "security settings do not read; compared once they do");
            return Ok(());
        }
    };
    let entity_id = resolved.entity_id();
    let last = state
        .storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            entity_kind: Some("security_settings".into()),
            entity_id: Some(entity_id.clone()),
            limit: 1,
            ..Default::default()
        })
        .await
        .map_err(storage_error)?
        .into_iter()
        .next();
    let recorded = last
        .as_ref()
        .map(|event| {
            serde_json::from_value::<SecuritySettingsResponse>(event.metadata["new_state"].clone())
                .map_err(snapshot_error)
        })
        .transpose()?;
    let prior = prior_reading(state, &current, recorded).await?;
    // What a hand edit changes, as each scope's reading shows it. The
    // install's file takes effect when the gateway restarts and its active
    // configuration reloads, so the install is compared on the checks in
    // force: an edit is recorded once it applies, with the direction it has.
    // A topic's file is read by every turn, while its checks in force also
    // follow the install's, so a topic is compared on what it holds itself.
    let changed_by_hand = |reading: &SecuritySettingsResponse| match reading.scope {
        SettingsScope::Install => serde_json::to_value(&reading.effective),
        SettingsScope::Topic { .. } => serde_json::to_value(&reading.overrides),
    };
    if changed_by_hand(&prior).map_err(snapshot_error)?
        == changed_by_hand(&current).map_err(snapshot_error)?
    {
        return Ok(());
    }
    let prior_gated = gated_tools_for(state, &resolved.location, &prior.effective)?;
    record_config_change(
        state,
        ConfigChange {
            entity_kind: "security_settings",
            entity_id: &entity_id,
            action: "read_security_settings_file",
            source: "config_file",
            session_id: None,
            summary: &format!(
                "security settings found in the configuration file for {}: {}",
                resolved.describe(),
                describe_change(&prior, &prior_gated, &current, &current_gated)
            ),
            prior_state: last.map(|event| event.metadata["new_state"].clone()),
            new_state: Some(serde_json::to_value(&current).map_err(snapshot_error)?),
        },
    )
    .await?;
    Ok(())
}

/// The reading a hand edit is described from. For the install, its last
/// record, or the shipped defaults before it has one. For a topic, the
/// overrides of its last record (none before it has one) over the install as
/// it reads now: what the install changed since is the install's own move,
/// recorded there, and is not said again of the topic.
async fn prior_reading(
    state: &AppState,
    current: &SecuritySettingsResponse,
    recorded: Option<SecuritySettingsResponse>,
) -> Result<SecuritySettingsResponse, ApiError> {
    let SettingsScope::Topic { .. } = current.scope else {
        return Ok(recorded.unwrap_or_else(|| SecuritySettingsResponse {
            available_tools: current.available_tools.clone(),
            scope: SettingsScope::Install,
            effective: shipped_defaults(),
            overrides: SecurityOverrides::default(),
            relaxed: Vec::new(),
        }));
    };
    let overrides = recorded
        .map(|reading| reading.overrides)
        .unwrap_or_default();
    let install = ResolvedScope::resolve(state, &SettingsScope::Install).await?;
    let install_reading = install.read(state).await?;
    let base = &install_reading.effective;
    let effective = EffectiveSecurityChecks {
        sandbox_enabled: overrides.sandbox_enabled.unwrap_or(base.sandbox_enabled),
        sandbox_network: overrides.sandbox_network.unwrap_or(base.sandbox_network),
        require_approval: overrides
            .require_approval
            .clone()
            .unwrap_or_else(|| base.require_approval.clone()),
        // The access gate is the install's alone.
        access_gate: base.access_gate,
    };
    let topic = ResolvedScope::resolve(state, &current.scope).await?;
    let gated = gated_tools_for(state, &topic.location, &effective)?;
    let relaxed = relaxations(
        &effective,
        &gated,
        &current.scope,
        &overrides,
        &install_reading.overrides,
    );
    Ok(SecuritySettingsResponse {
        available_tools: current.available_tools.clone(),
        scope: current.scope.clone(),
        effective,
        overrides,
        relaxed,
    })
}

/// The tools a turn at `location` would ask about under `checks`' approval
/// list, bundles expanded as the location's configuration defines them.
fn gated_tools_for(
    state: &AppState,
    location: &ScopeLocation,
    checks: &EffectiveSecurityChecks,
) -> Result<Vec<String>, ApiError> {
    let mut config = scope_config(state, location)?;
    config.tools.permissions.require_approval = config_entries(&checks.require_approval)?;
    Ok(crate::turn::expand_require_approval_entries(&config)
        .into_iter()
        .map(|entry| entry.tool_name)
        .collect())
}

/// A scope with its configuration file and location resolved.
struct ResolvedScope {
    scope: SettingsScope,
    location: ScopeLocation,
    config_path: PathBuf,
    /// The topic's name, for the change summary; absent for the install.
    topic_name: Option<String>,
}

impl ResolvedScope {
    async fn resolve(state: &AppState, scope: &SettingsScope) -> Result<Self, ApiError> {
        match scope {
            SettingsScope::Install => Ok(Self {
                scope: scope.clone(),
                location: ScopeLocation::General,
                config_path: state.config_root.join("config.toml"),
                topic_name: None,
            }),
            SettingsScope::Topic { topic_id } => {
                let topic = state
                    .topic_store
                    .get(*topic_id)
                    .await
                    .map_err(storage_error)?
                    .ok_or_else(|| ApiError::not_found("topic", *topic_id))?;
                if topic.is_general {
                    return Err(ApiError::validation(
                        "the general scope has no settings of its own; its sessions run under the install's".into(),
                    ));
                }
                let location = topic.location();
                Ok(Self {
                    scope: scope.clone(),
                    config_path: location.data_dir(&state.config_root).join("config.toml"),
                    location,
                    topic_name: Some(topic.name),
                })
            }
        }
    }

    fn entity_id(&self) -> String {
        match &self.scope {
            SettingsScope::Install => "install".to_owned(),
            SettingsScope::Topic { topic_id } => topic_id.to_string(),
        }
    }

    fn describe(&self) -> String {
        match &self.topic_name {
            None => "the install".to_owned(),
            Some(name) => format!("topic {name}"),
        }
    }

    /// The scope as it reads now: effective checks through the cascade, the
    /// scope's own file, and the relaxations each attributed to the scope
    /// whose setting caused it.
    async fn read(&self, state: &AppState) -> Result<SecuritySettingsResponse, ApiError> {
        Ok(self.reading(state).await?.0)
    }

    /// The scope's reading, beside the tools a turn in it asks about.
    async fn reading(
        &self,
        state: &AppState,
    ) -> Result<(SecuritySettingsResponse, Vec<String>), ApiError> {
        let overrides = overrides_from_partial(&read_partial(&self.config_path).await?)?;
        let (effective, gated_tools) = effective_checks(state, &self.location)?;
        let install_overrides = match self.scope {
            SettingsScope::Install => overrides.clone(),
            SettingsScope::Topic { .. } => overrides_from_partial(
                &read_partial(&state.config_root.join("config.toml")).await?,
            )?,
        };
        let relaxed = relaxations(
            &effective,
            &gated_tools,
            &self.scope,
            &overrides,
            &install_overrides,
        );
        let dispatcher = state.active_tool_dispatcher();
        let mut available_tools: Vec<String> = dispatcher
            .registry()
            .list()
            .into_iter()
            .map(str::to_owned)
            .collect();
        available_tools.sort();
        Ok((
            SecuritySettingsResponse {
                available_tools,
                scope: self.scope.clone(),
                effective,
                overrides,
                relaxed,
            },
            gated_tools,
        ))
    }
}

/// The checks as the cascade resolves them for `location`, with no agent
/// overlay: the install's active configuration for the general scope, the
/// topic's file over it for a topic. Beside them, the tools a turn there
/// asks about, with approval entries naming a bundle expanded to its tools.
fn effective_checks(
    state: &AppState,
    location: &ScopeLocation,
) -> Result<(EffectiveSecurityChecks, Vec<String>), ApiError> {
    let config = scope_config(state, location)?;
    let gated_tools = crate::turn::expand_require_approval_entries(&config)
        .into_iter()
        .map(|entry| entry.tool_name)
        .collect();
    Ok((
        EffectiveSecurityChecks {
            sandbox_enabled: config.sandbox.enabled,
            sandbox_network: config.sandbox.network,
            require_approval: wire_entries(&config.tools.permissions.require_approval)?,
            access_gate: config.server.access,
        },
        gated_tools,
    ))
}

/// The configuration a turn at `location` runs under, with no agent
/// overlay: the install's active configuration for the general scope, the
/// topic's file over it for a topic.
fn scope_config(
    state: &AppState,
    location: &ScopeLocation,
) -> Result<swage_config::ResolvedConfig, ApiError> {
    if location.is_general() {
        return Ok(state.active_config());
    }
    crate::turn::load_session_config_from_root(
        &state.config_root,
        state.active_config(),
        location,
        RESERVED_WORKFLOW_AGENT_ID,
    )
    .map_err(ApiError::from)
}

/// The shipped defaults every relaxation is measured against.
fn shipped_defaults() -> EffectiveSecurityChecks {
    let sandbox = swage_config::SandboxConfig::default();
    let permissions = swage_config::ToolPermissionConfig::default();
    EffectiveSecurityChecks {
        sandbox_enabled: sandbox.enabled,
        sandbox_network: sandbox.network,
        require_approval: wire_entries(&permissions.require_approval)
            .expect("the shipped approval list is a valid wire list"),
        access_gate: swage_config::ServerConfig::default().access,
    }
}

/// Each check standing below the shipped default, attributed to the scope
/// whose own setting put it there: the topic when its override sets the
/// field, the install otherwise.
fn relaxations(
    effective: &EffectiveSecurityChecks,
    gated_tools: &[String],
    scope: &SettingsScope,
    scope_overrides: &SecurityOverrides,
    install_overrides: &SecurityOverrides,
) -> Vec<RelaxedCheck> {
    let defaults = shipped_defaults();
    let relaxed_by = |topic_sets: bool, install_sets: bool| -> SettingsScope {
        match scope {
            SettingsScope::Topic { .. } if topic_sets => scope.clone(),
            _ if install_sets => SettingsScope::Install,
            // Neither file sets it, yet it differs from the default: an agent
            // overlay or an older file shape; attribute to the install, the
            // scope whose operator can see every file.
            _ => SettingsScope::Install,
        }
    };
    let mut relaxed = Vec::new();
    if defaults.sandbox_enabled && !effective.sandbox_enabled {
        relaxed.push(RelaxedCheck {
            check: SecurityCheck::Sandbox,
            relaxed_by: relaxed_by(
                scope_overrides.sandbox_enabled.is_some(),
                install_overrides.sandbox_enabled.is_some(),
            ),
            detail: "The per-turn sandbox is off: shell, Python and file tools run without it."
                .into(),
        });
    }
    let missing: Vec<&str> = defaults
        .require_approval
        .iter()
        .map(RequireApprovalEntry::tool_name)
        .filter(|tool| !gated_tools.iter().any(|gated| gated == tool))
        .collect();
    if !missing.is_empty() {
        relaxed.push(RelaxedCheck {
            check: SecurityCheck::ApprovalPrompts,
            relaxed_by: relaxed_by(
                scope_overrides.require_approval.is_some(),
                install_overrides.require_approval.is_some(),
            ),
            detail: format!(
                "Attended sessions are not asked before these high-risk tools run: {}.",
                missing.join(", ")
            ),
        });
    }
    if defaults.access_gate == AccessGateMode::Token
        && effective.access_gate != AccessGateMode::Token
    {
        relaxed.push(RelaxedCheck {
            check: SecurityCheck::AccessGate,
            // The gate is install-wide: whichever scope is read, the install set it.
            relaxed_by: SettingsScope::Install,
            detail: match effective.access_gate {
                AccessGateMode::Warn => {
                    "A request from beyond loopback without the token is admitted and logged."
                        .into()
                }
                _ => "Requests from beyond loopback are admitted without a token.".into(),
            },
        });
    }
    relaxed
}

/// What a save did to the checks, each named with the way it moved. The
/// approval prompts move by the tools a turn asks about (`*_gated`, bundles
/// expanded), so a tool outside the shipped list counts, and a bundle in
/// place of the tools it holds is no move at all.
fn describe_change(
    prior: &SecuritySettingsResponse,
    prior_gated: &[String],
    current: &SecuritySettingsResponse,
    current_gated: &[String],
) -> String {
    let changes: Vec<String> = [
        SecurityCheck::Sandbox,
        SecurityCheck::ApprovalPrompts,
        SecurityCheck::AccessGate,
    ]
    .into_iter()
    .filter_map(|check| {
        let find = |reading: &SecuritySettingsResponse| {
            reading
                .relaxed
                .iter()
                .find(|entry| entry.check == check)
                .cloned()
        };
        let (before, after) = (find(prior), find(current));
        let movement = match check {
            SecurityCheck::Sandbox => relaxation_movement(before, after, || None)?,
            SecurityCheck::AccessGate => relaxation_movement(before, after, || {
                let strictness = |mode: AccessGateMode| match mode {
                    AccessGateMode::Token => 2,
                    AccessGateMode::Warn => 1,
                    AccessGateMode::Off => 0,
                };
                Some(
                    strictness(current.effective.access_gate)
                        .cmp(&strictness(prior.effective.access_gate)),
                )
            })?,
            SecurityCheck::ApprovalPrompts => {
                let asked = |tools: &[String]| -> std::collections::BTreeSet<String> {
                    tools.iter().cloned().collect()
                };
                let (asked_before, asked_after) = (asked(prior_gated), asked(current_gated));
                if asked_before == asked_after {
                    return None;
                }
                if asked_after.is_subset(&asked_before) {
                    if before.is_some() {
                        "relaxed further"
                    } else {
                        "relaxed"
                    }
                } else if asked_before.is_subset(&asked_after) {
                    match (before, after) {
                        (_, Some(_)) => "partly restored",
                        (Some(_), None) => "restored",
                        (None, None) => "tightened",
                    }
                } else {
                    "relaxed differently"
                }
            }
        };
        Some(format!("{} {movement}", check_name(check)))
    })
    .collect();
    if changes.is_empty() {
        return "no check relaxed or restored".to_owned();
    }
    changes.join(", ")
}

/// A check as a record's summary names it.
fn check_name(check: SecurityCheck) -> &'static str {
    match check {
        SecurityCheck::Sandbox => "sandbox",
        SecurityCheck::ApprovalPrompts => "approval prompts",
        SecurityCheck::AccessGate => "access gate",
    }
}

/// How a check that is either on or relaxed moved between two readings of
/// its relaxation; `order` compares the two relaxed states, `Less` where the
/// current one lets more through, and is asked only when both are relaxed
/// and differ.
fn relaxation_movement(
    before: Option<RelaxedCheck>,
    after: Option<RelaxedCheck>,
    order: impl FnOnce() -> Option<std::cmp::Ordering>,
) -> Option<&'static str> {
    use std::cmp::Ordering;
    match (before, after) {
        (None, None) => None,
        (None, Some(_)) => Some("relaxed"),
        (Some(_), None) => Some("restored"),
        (Some(before), Some(after)) if before == after => None,
        (Some(_), Some(_)) => Some(match order() {
            Some(Ordering::Less) => "relaxed further",
            Some(Ordering::Greater) => "partly restored",
            _ => "relaxed differently",
        }),
    }
}

/// What a scope's own file says about the security checks.
fn overrides_from_partial(
    partial: &swage_config::PartialConfig,
) -> Result<SecurityOverrides, ApiError> {
    Ok(SecurityOverrides {
        sandbox_enabled: partial.sandbox.as_ref().and_then(|sandbox| sandbox.enabled),
        sandbox_network: partial.sandbox.as_ref().and_then(|sandbox| sandbox.network),
        require_approval: partial
            .tools
            .as_ref()
            .and_then(|tools| tools.require_approval.as_ref())
            .map(|entries| wire_entries(entries))
            .transpose()?,
        access_gate: partial.server.as_ref().and_then(|server| server.access),
    })
}

/// Apply supplied overrides to the scope's partial configuration. Omission
/// preserves the stored setting; explicit null clears it.
fn apply_overrides(
    partial: &mut swage_config::PartialConfig,
    overrides: &SaveSecuritySettingsRequest,
) -> Result<(), ApiError> {
    if let Some(enabled) = overrides.sandbox_enabled {
        partial.sandbox.get_or_insert_with(Default::default).enabled = enabled;
    }
    if let Some(network) = overrides.sandbox_network {
        partial.sandbox.get_or_insert_with(Default::default).network = network;
    }
    if partial.sandbox.as_ref().is_some_and(|sandbox| {
        sandbox.enabled.is_none()
            && sandbox.allow_degraded_execution.is_none()
            && sandbox.network.is_none()
            && sandbox.egress_hosts.is_none()
            && sandbox.environment_passthrough.is_none()
    }) {
        partial.sandbox = None;
    }
    if let Some(entries) = &overrides.require_approval {
        let entries = entries
            .as_ref()
            .map(|entries| config_entries(entries))
            .transpose()?;
        partial
            .tools
            .get_or_insert_with(Default::default)
            .require_approval = entries;
    }
    if let Some(access) = overrides.access_gate {
        partial.server.get_or_insert_with(Default::default).access = access;
    }
    if partial.server.as_ref().is_some_and(|server| {
        server.host.is_none() && server.port.is_none() && server.access.is_none()
    }) {
        partial.server = None;
    }
    Ok(())
}

/// The install's running configuration takes the saved overrides at once,
/// so the next turn runs under them without a restart.
fn apply_to_active_config(state: &AppState, partial: &swage_config::PartialConfig) {
    let mut config = state
        .runtime_config
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let defaults = swage_config::SandboxConfig::default();
    let sandbox = partial.sandbox.clone().unwrap_or_default();
    config.sandbox.enabled = sandbox.enabled.unwrap_or(defaults.enabled);
    config.sandbox.network = sandbox.network.unwrap_or(defaults.network);
    config.tools.permissions.require_approval = partial
        .tools
        .as_ref()
        .and_then(|tools| tools.require_approval.clone())
        .unwrap_or_else(|| swage_config::ToolPermissionConfig::default().require_approval);
    config.server.access = partial
        .server
        .as_ref()
        .and_then(|server| server.access)
        .unwrap_or(swage_config::ServerConfig::default().access);
}

fn validate_overrides(
    scope: &SettingsScope,
    overrides: &SaveSecuritySettingsRequest,
) -> Result<(), ApiError> {
    if overrides.access_gate.is_some() && *scope != SettingsScope::Install {
        return Err(ApiError::validation(
            "the access gate admits a client before any topic is chosen, so it is relaxed for the whole install only".into(),
        ));
    }
    if let Some(Some(entries)) = &overrides.require_approval
        && let Some(blank) = entries
            .iter()
            .find(|entry| entry.tool_name().trim().is_empty())
    {
        return Err(ApiError::validation(format!(
            "an approval entry names no tool: {blank:?}"
        )));
    }
    Ok(())
}

fn wire_entries(
    entries: &[swage_config::model::RequireApprovalEntry],
) -> Result<Vec<RequireApprovalEntry>, ApiError> {
    serde_json::from_value(serde_json::to_value(entries).map_err(snapshot_error)?)
        .map_err(snapshot_error)
}

fn config_entries(
    entries: &[RequireApprovalEntry],
) -> Result<Vec<swage_config::model::RequireApprovalEntry>, ApiError> {
    serde_json::from_value(serde_json::to_value(entries).map_err(snapshot_error)?)
        .map_err(snapshot_error)
}

fn storage_error(error: swage_core::StorageError) -> ApiError {
    ApiError::from(swage_core::GatewayError::from(error))
}

fn snapshot_error(error: impl std::fmt::Display) -> ApiError {
    ApiError::validation(format!("invalid security settings: {error}"))
}

async fn read_partial(path: &Path) -> Result<swage_config::PartialConfig, ApiError> {
    if !path.exists() {
        return Ok(swage_config::PartialConfig::default());
    }
    let body = tokio::fs::read_to_string(path)
        .await
        .map_err(|error| ApiError::validation(format!("failed to read config: {error}")))?;
    toml::from_str(&body)
        .map_err(|error| ApiError::validation(format!("failed to parse config: {error}")))
}

async fn write_partial(path: &Path, partial: &swage_config::PartialConfig) -> Result<(), ApiError> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|error| {
            ApiError::validation(format!("failed to create config directory: {error}"))
        })?;
    }
    let body = toml::to_string_pretty(partial)
        .map_err(|error| ApiError::validation(format!("failed to serialise settings: {error}")))?;
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        swage_client::runtime::write_atomically(&path, body.as_bytes())
    })
    .await
    .map_err(|error| ApiError::internal(format!("config write task failed: {error}")))?
    .map_err(|error| ApiError::validation(format!("failed to write config: {error}")))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_storage::store::{AuditStore, TopicStore};
    use swage_storage::{NewTopic, SqliteStorage, Storage};

    use super::*;

    async fn fixture() -> (AppState, Arc<SqliteStorage>, tempfile::TempDir) {
        let root = tempfile::tempdir().expect("config root");
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let config = swage_config::ResolvedConfig::default();
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::turn::tests::MockProvider::new(vec![]))
                as Arc<dyn swage_provider::LlmProvider>,
            config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_path_buf(),
        );
        (state, storage, root)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn absent_overrides_preserve_stored_security_after_permanent_approval() {
        let (state, _, _root) = fixture().await;
        save_security_settings(
            &state,
            SettingsScope::Install,
            save(SecurityOverrides {
                sandbox_enabled: Some(false),
                sandbox_network: None,
                access_gate: Some(AccessGateMode::Warn),
                require_approval: Some(vec![
                    RequireApprovalEntry::Simple("shell".into()),
                    RequireApprovalEntry::Simple("file_write".into()),
                ]),
            }),
        )
        .await
        .unwrap();
        crate::settings::persist_permanent_tool_approval_globally(&state, "shell")
            .await
            .unwrap();
        let updated = save_security_settings(
            &state,
            SettingsScope::Install,
            serde_json::from_value(serde_json::json!({"sandbox_enabled": true})).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(
            serde_json::to_value(&updated.overrides.require_approval).unwrap(),
            serde_json::json!(["file_write"]),
            "sandbox-only save changed the permanently approved list"
        );
        assert_eq!(updated.overrides.access_gate, Some(AccessGateMode::Warn));
        let replaced = save_security_settings(
            &state,
            SettingsScope::Install,
            serde_json::from_value(serde_json::json!({"require_approval": []})).unwrap(),
        )
        .await
        .unwrap();
        assert!(replaced.effective.require_approval.is_empty());
        assert_eq!(replaced.overrides.sandbox_enabled, Some(true));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn explicit_null_clears_only_the_named_security_overrides() {
        let (state, _, _root) = fixture().await;
        save_security_settings(
            &state,
            SettingsScope::Install,
            save(SecurityOverrides {
                sandbox_enabled: Some(false),
                sandbox_network: None,
                require_approval: Some(vec![]),
                access_gate: Some(AccessGateMode::Warn),
            }),
        )
        .await
        .unwrap();
        let reset = save_security_settings(
            &state,
            SettingsScope::Install,
            serde_json::from_value(serde_json::json!({"sandbox_enabled": null})).unwrap(),
        )
        .await
        .unwrap();
        assert!(reset.overrides.sandbox_enabled.is_none());
        assert!(reset.effective.sandbox_enabled);
        assert_eq!(reset.overrides.access_gate, Some(AccessGateMode::Warn));
        assert!(reset.overrides.require_approval.unwrap().is_empty());
        let reset = save_security_settings(
            &state,
            SettingsScope::Install,
            serde_json::from_value(
                serde_json::json!({"require_approval": null, "access_gate": null}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
        assert!(no_overrides(&reset.overrides));
        assert_eq!(reset.effective.access_gate, AccessGateMode::Token);
        assert_eq!(
            reset.effective.require_approval.len(),
            shipped_defaults().require_approval.len()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn permanent_install_approval_preserves_concurrent_security_save() {
        permanent_approval_preserves_concurrent_security_save(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn permanent_topic_approval_preserves_concurrent_security_save() {
        permanent_approval_preserves_concurrent_security_save(true).await;
    }

    async fn permanent_approval_preserves_concurrent_security_save(topic_scope: bool) {
        let (state, storage, root) = fixture().await;
        let topic = if topic_scope {
            Some(
                TopicStore::create(
                    storage.as_ref(),
                    NewTopic {
                        name: "Orchard".into(),
                        slug: "orchard".into(),
                    },
                )
                .await
                .unwrap(),
            )
        } else {
            None
        };
        let scope = topic
            .as_ref()
            .map_or(SettingsScope::Install, |topic| SettingsScope::Topic {
                topic_id: topic.id,
            });
        let entries = |names: &[&str]| {
            names
                .iter()
                .map(|name| RequireApprovalEntry::Simple((*name).into()))
                .collect()
        };
        save_security_settings(
            &state,
            scope.clone(),
            save(SecurityOverrides {
                require_approval: Some(entries(&["shell", "file_write"])),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        let path = topic.as_ref().map_or_else(
            || root.path().join("config.toml"),
            |topic| topic.location().data_dir(root.path()).join("config.toml"),
        );
        let (waiting, resume) = crate::settings::config_write_pause::before_write(path.clone());
        let approval_state = state.clone();
        let approval = tokio::spawn(async move {
            if let Some(topic) = topic {
                crate::settings::persist_permanent_tool_approval_for_topic(
                    &approval_state,
                    &topic,
                    RESERVED_WORKFLOW_AGENT_ID,
                    "shell",
                )
                .await
                .unwrap();
            } else {
                crate::settings::persist_permanent_tool_approval_globally(&approval_state, "shell")
                    .await
                    .unwrap();
            }
        });
        // Pause immediately before the update lock, after any configuration
        // resolved by the caller. Complete a security save in that gap.
        waiting.await.unwrap();
        save_security_settings(
            &state,
            scope,
            save(SecurityOverrides {
                require_approval: Some(entries(&["shell", "file_write", "file_read"])),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        resume.send(()).unwrap();
        approval.await.unwrap();
        let partial = read_partial(&path).await.unwrap();
        assert_eq!(
            serde_json::to_value(partial.tools.unwrap().require_approval.unwrap()).unwrap(),
            serde_json::json!(["file_write", "file_read"]),
            "successful security save was lost by the concurrent permanent approval"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_general_and_security_saves_preserve_both_fields() {
        let (state, _, root) = fixture().await;
        let mut general = general_save_from_reading(&state).await;
        general["tool_runtime"]["max_output_bytes"] = serde_json::json!(123_456);
        let path = root.path().join("config.toml");
        let (waiting, resume) = crate::settings::config_write_pause::before_write(path.clone());
        let general_state = state.clone();
        let general_save = tokio::spawn(async move {
            crate::settings::save_settings(
                &general_state,
                serde_json::from_value(general).unwrap(),
            )
            .await
            .unwrap();
        });
        // The general save has read the file and is about to replace it.
        waiting.await.unwrap();
        let security_state = state.clone();
        let mut security_save = tokio::spawn(async move {
            save_security_settings(
                &security_state,
                SettingsScope::Install,
                save(SecurityOverrides {
                    sandbox_enabled: Some(false),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        });
        // An unprotected writer finishes here; a serialised writer waits for
        // the paused save. Keep the pending task alive across the timeout.
        let security_finished =
            tokio::time::timeout(std::time::Duration::from_secs(5), &mut security_save).await;
        resume.send(()).unwrap();
        general_save.await.unwrap();
        match security_finished {
            Ok(result) => result.unwrap(),
            Err(_) => security_save.await.unwrap(),
        }
        let partial = read_partial(&path).await.unwrap();
        assert_eq!(
            partial.tools.as_ref().unwrap().max_output_bytes,
            Some(123_456),
            "successful general save was lost by the concurrent security save"
        );
        assert_eq!(
            overrides_from_partial(&partial).unwrap().sandbox_enabled,
            Some(false),
            "successful security save was lost by the concurrent general save"
        );
    }

    /// A general save built from the settings reading the way a client
    /// builds one: everything but the security fields and the restart flags.
    async fn general_save_from_reading(state: &AppState) -> serde_json::Value {
        let mut general =
            serde_json::to_value(crate::settings::load_settings(state).await.unwrap()).unwrap();
        let fields = general.as_object_mut().unwrap();
        for field in ["sandbox", "restart_required", "can_restart"] {
            fields.remove(field);
        }
        fields["tool_permissions"]
            .as_object_mut()
            .unwrap()
            .remove("require_approval");
        general
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_general_save_carrying_security_fields_is_refused() {
        let (state, _, _root) = fixture().await;
        let general = general_save_from_reading(&state).await;
        let mut with_sandbox = general.clone();
        with_sandbox["sandbox"] =
            serde_json::json!({"enabled": false, "allow_degraded_execution": false});
        let mut with_approvals = general;
        with_approvals["tool_permissions"]["require_approval"] = serde_json::json!([]);
        for (body, field) in [
            (with_sandbox, "sandbox"),
            (with_approvals, "require_approval"),
        ] {
            let refused = serde_json::from_value::<
                swage_protocol::client::settings::SaveSettingsRequest,
            >(body)
            .unwrap_err();
            assert!(
                refused
                    .to_string()
                    .contains(&format!("unknown field `{field}`")),
                "{refused}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_approval_entry_naming_a_bundle_covers_its_tools() {
        let (state, _, _root) = fixture().await;
        let shipped: Vec<String> = shipped_defaults()
            .require_approval
            .iter()
            .map(|entry| entry.tool_name().to_owned())
            .collect();
        let mut config = state.active_config();
        config
            .tools
            .permissions
            .bundles
            .insert("risky".into(), shipped);
        config.tools.permissions.require_approval =
            vec![swage_config::model::RequireApprovalEntry::Simple(
                "risky".into(),
            )];
        *state.runtime_config.write().unwrap() = config;
        let reading = read_security_settings(&state, SettingsScope::Install)
            .await
            .unwrap();
        assert!(
            reading.relaxed.is_empty(),
            "a bundle of the shipped tools still asks about each: {:?}",
            reading.relaxed
        );
    }

    #[tokio::test]
    async fn security_reading_lists_the_active_registry_for_the_picker() {
        let (state, _, _root) = fixture().await;
        state.replace_runtime(
            state.active_config(),
            state.active_provider(),
            crate::tool::ToolDispatcher::allow_all(vec![Arc::new(
                crate::tool::file_read::FileReadTool {
                    max_output_bytes: 4096,
                },
            )
                as Arc<dyn crate::tool::Tool>]),
        );
        let reading = read_security_settings(&state, SettingsScope::Install)
            .await
            .expect("reading");
        assert_eq!(reading.available_tools, vec!["file_read"]);
    }

    fn save(overrides: SecurityOverrides) -> SaveSecuritySettingsRequest {
        serde_json::from_value(serde_json::to_value(overrides).unwrap()).unwrap()
    }

    fn no_overrides(overrides: &SecurityOverrides) -> bool {
        overrides.sandbox_enabled.is_none()
            && overrides.sandbox_network.is_none()
            && overrides.require_approval.is_none()
            && overrides.access_gate.is_none()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_install_ships_every_check_on_and_relaxing_the_sandbox_applies_at_once() {
        let (state, storage, root) = fixture().await;
        let before = read_security_settings(&state, SettingsScope::Install)
            .await
            .expect("read");
        assert!(before.effective.sandbox_enabled);
        assert_eq!(
            before.effective.require_approval.len(),
            shipped_defaults().require_approval.len()
        );
        assert!(no_overrides(&before.overrides));
        assert!(before.relaxed.is_empty());

        let after = save_security_settings(
            &state,
            SettingsScope::Install,
            save(SecurityOverrides {
                sandbox_enabled: Some(false),
                ..Default::default()
            }),
        )
        .await
        .expect("save");
        assert!(!after.effective.sandbox_enabled);
        assert_eq!(after.overrides.sandbox_enabled, Some(false));
        assert_eq!(after.relaxed.len(), 1);
        assert_eq!(after.relaxed[0].check, SecurityCheck::Sandbox);
        assert_eq!(after.relaxed[0].relaxed_by, SettingsScope::Install);
        assert!(
            !state.active_config().sandbox.enabled,
            "the running gateway reads the relaxation without a restart"
        );
        let written = std::fs::read_to_string(root.path().join("config.toml")).expect("file");
        assert!(
            written.contains("[sandbox]") && written.contains("enabled = false"),
            "{written}"
        );
        let reloaded = swage_config::load_resolved_config_from(
            root.path(),
            &ScopeLocation::General,
            "default",
        )
        .expect("the saved file reloads");
        assert!(!reloaded.sandbox.enabled);

        let changes = storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                entity_kind: Some("security_settings".into()),
                ..Default::default()
            })
            .await
            .expect("audit read");
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].entity_id, "install");
        assert_eq!(changes[0].event_kind, "configuration_change");
        assert_eq!(
            changes[0].metadata["prior_state"]["effective"]["sandbox_enabled"],
            true
        );
        assert_eq!(
            changes[0].metadata["new_state"]["effective"]["sandbox_enabled"],
            false
        );
        assert!(changes[0].summary.contains("sandbox relaxed"));

        // Clearing the override restores the shipped default.
        let restored = save_security_settings(
            &state,
            SettingsScope::Install,
            serde_json::from_value(serde_json::json!({"sandbox_enabled": null})).unwrap(),
        )
        .await
        .expect("clear");
        assert!(restored.effective.sandbox_enabled);
        assert!(restored.relaxed.is_empty());
        assert!(state.active_config().sandbox.enabled);
    }

    /// A save that moves a relaxed check says which way it moved it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_to_a_relaxed_check_is_recorded_in_its_direction() {
        let (state, storage, _root) = fixture().await;
        for body in [
            serde_json::json!({"require_approval": []}),
            serde_json::json!({"require_approval": ["shell"]}),
            serde_json::json!({"require_approval": []}),
        ] {
            save_security_settings(
                &state,
                SettingsScope::Install,
                serde_json::from_value(body).unwrap(),
            )
            .await
            .expect("save");
        }
        let mut changes = storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                entity_kind: Some("security_settings".into()),
                ..Default::default()
            })
            .await
            .expect("audit read");
        changes.sort_by_key(|event| event.created_at);
        let summaries: Vec<&str> = changes.iter().map(|event| event.summary.as_str()).collect();
        assert_eq!(
            summaries,
            [
                "security settings saved for the install: approval prompts relaxed",
                "security settings saved for the install: approval prompts partly restored",
                "security settings saved for the install: approval prompts relaxed further",
            ]
        );
    }

    /// The approval prompts move by the tools a turn would ask about: a tool
    /// beyond the shipped list counts, and a bundle in place of its tools
    /// moves nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_approval_prompts_move_by_the_tools_asked_about() {
        let (state, storage, _root) = fixture().await;
        let mut config = state.active_config();
        config.tools.permissions.bundles.insert(
            "editing".into(),
            vec!["file_edit".into(), "file_write".into()],
        );
        *state.runtime_config.write().unwrap() = config;
        let shipped = ["shell", "file_edit", "file_write", "python_execute"];
        let with_browser = [&shipped[..], &["browser_navigate"]].concat();
        for body in [
            serde_json::json!({"require_approval": with_browser}),
            serde_json::json!({"require_approval": shipped}),
            serde_json::json!({"require_approval": ["shell", "editing", "python_execute"]}),
        ] {
            save_security_settings(
                &state,
                SettingsScope::Install,
                serde_json::from_value(body).unwrap(),
            )
            .await
            .expect("save");
        }
        let mut changes = storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                entity_kind: Some("security_settings".into()),
                ..Default::default()
            })
            .await
            .expect("audit read");
        changes.sort_by_key(|event| event.created_at);
        let summaries: Vec<&str> = changes.iter().map(|event| event.summary.as_str()).collect();
        assert_eq!(
            summaries,
            [
                "security settings saved for the install: approval prompts tightened",
                "security settings saved for the install: approval prompts relaxed",
                "security settings saved for the install: no check relaxed or restored",
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_relaxation_is_recorded_when_it_is_made_and_not_on_later_saves() {
        let (state, storage, _root) = fixture().await;
        // Each save supplies only the fields it names; the rest stand.
        for body in [
            serde_json::json!({"sandbox_enabled": false}),
            serde_json::json!({"sandbox_enabled": false}),
            serde_json::json!({}),
            serde_json::json!({"access_gate": "token"}),
            serde_json::json!({"sandbox_enabled": null}),
        ] {
            save_security_settings(
                &state,
                SettingsScope::Install,
                serde_json::from_value(body).unwrap(),
            )
            .await
            .expect("save");
        }

        let mut changes = storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                entity_kind: Some("security_settings".into()),
                ..Default::default()
            })
            .await
            .expect("audit read");
        changes.sort_by_key(|event| event.created_at);
        let summaries: Vec<&str> = changes.iter().map(|event| event.summary.as_str()).collect();
        assert_eq!(
            summaries,
            [
                "security settings saved for the install: sandbox relaxed",
                "security settings saved for the install: no check relaxed or restored",
                "security settings saved for the install: sandbox restored",
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn confining_the_sandbox_network_applies_at_once_and_survives_other_saves() {
        use swage_protocol::client::settings::SandboxNetwork;
        let (state, _storage, root) = fixture().await;
        let before = read_security_settings(&state, SettingsScope::Install)
            .await
            .expect("read");
        assert_eq!(before.effective.sandbox_network, SandboxNetwork::Open);

        let confined = save_security_settings(
            &state,
            SettingsScope::Install,
            serde_json::from_value(serde_json::json!({"sandbox_network": "none"})).unwrap(),
        )
        .await
        .expect("save");
        assert_eq!(confined.effective.sandbox_network, SandboxNetwork::None);
        assert_eq!(
            confined.overrides.sandbox_network,
            Some(SandboxNetwork::None)
        );
        assert!(confined.relaxed.is_empty(), "confining relaxes nothing");
        assert_eq!(state.active_config().sandbox.network, SandboxNetwork::None);

        // A save of another sandbox setting keeps the network as it was.
        save_security_settings(
            &state,
            SettingsScope::Install,
            serde_json::from_value(serde_json::json!({"sandbox_enabled": null})).unwrap(),
        )
        .await
        .expect("save");
        let reloaded = swage_config::load_resolved_config_from(
            root.path(),
            &ScopeLocation::General,
            "default",
        )
        .expect("the saved file reloads");
        assert_eq!(reloaded.sandbox.network, SandboxNetwork::None);

        let opened = save_security_settings(
            &state,
            SettingsScope::Install,
            serde_json::from_value(serde_json::json!({"sandbox_network": null})).unwrap(),
        )
        .await
        .expect("clear");
        assert_eq!(opened.effective.sandbox_network, SandboxNetwork::Open);
        assert_eq!(state.active_config().sandbox.network, SandboxNetwork::Open);
    }

    async fn security_summaries(storage: &SqliteStorage) -> Vec<String> {
        let mut changes = storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                entity_kind: Some("security_settings".into()),
                ..Default::default()
            })
            .await
            .expect("audit read");
        changes.sort_by_key(|event| event.created_at);
        changes.into_iter().map(|event| event.summary).collect()
    }

    /// A topic's file edited by hand is recorded once when a turn first runs
    /// under it, and its undoing once; a relaxation made by a save, or
    /// inherited from the install, is not recorded again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_relaxation_written_into_a_file_is_recorded_once() {
        let (state, storage, root) = fixture().await;
        let topic = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "Orchard".into(),
                slug: "orchard".into(),
            },
        )
        .await
        .expect("topic");
        record_relaxations_set_in_files(&state, Some(topic.id))
            .await
            .expect("reconcile");
        assert!(security_summaries(&storage).await.is_empty());

        let topic_config = topic.location().data_dir(root.path()).join("config.toml");
        std::fs::create_dir_all(topic_config.parent().unwrap()).unwrap();
        std::fs::write(&topic_config, "[sandbox]\nenabled = false\n").unwrap();
        for _ in 0..2 {
            record_relaxations_set_in_files(&state, Some(topic.id))
                .await
                .expect("reconcile");
        }
        std::fs::write(&topic_config, "").unwrap();
        record_relaxations_set_in_files(&state, Some(topic.id))
            .await
            .expect("reconcile");

        save_security_settings(
            &state,
            SettingsScope::Install,
            serde_json::from_value(serde_json::json!({"sandbox_enabled": false})).unwrap(),
        )
        .await
        .expect("install save");
        record_relaxations_set_in_files(&state, Some(topic.id))
            .await
            .expect("reconcile");

        // A prompt added through a save and taken out of the file by hand.
        let scope = SettingsScope::Topic { topic_id: topic.id };
        save_security_settings(
            &state,
            scope,
            serde_json::from_value(serde_json::json!({"require_approval": [
                "shell", "file_edit", "file_write", "python_execute", "browser_navigate"
            ]}))
            .unwrap(),
        )
        .await
        .expect("topic save");
        let written = std::fs::read_to_string(&topic_config).unwrap();
        assert!(written.contains("browser_navigate"), "{written}");
        std::fs::write(
            &topic_config,
            "[tools]\nrequire_approval = [\"shell\", \"file_edit\", \"file_write\", \"python_execute\"]\n",
        )
        .unwrap();
        for _ in 0..2 {
            record_relaxations_set_in_files(&state, Some(topic.id))
                .await
                .expect("reconcile");
        }

        assert_eq!(
            security_summaries(&storage).await,
            [
                "security settings found in the configuration file for topic Orchard: sandbox relaxed",
                "security settings found in the configuration file for topic Orchard: sandbox restored",
                "security settings saved for the install: sandbox relaxed",
                "security settings saved for topic Orchard: approval prompts tightened",
                "security settings found in the configuration file for topic Orchard: approval prompts relaxed",
            ]
        );
    }

    /// A topic's hand edit names only what the topic's file changed: the
    /// install's relaxation since the topic's last record is the install's.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_topic_file_edit_names_only_the_topics_own_change() {
        let (state, storage, root) = fixture().await;
        let topic = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "Meadow".into(),
                slug: "meadow".into(),
            },
        )
        .await
        .expect("topic");
        save_security_settings(
            &state,
            SettingsScope::Topic { topic_id: topic.id },
            serde_json::from_value(serde_json::json!({"require_approval": [
                "shell", "file_edit", "file_write", "python_execute", "browser_navigate"
            ]}))
            .unwrap(),
        )
        .await
        .expect("topic save");
        save_security_settings(
            &state,
            SettingsScope::Install,
            serde_json::from_value(serde_json::json!({"sandbox_enabled": false})).unwrap(),
        )
        .await
        .expect("install save");
        std::fs::write(
            topic.location().data_dir(root.path()).join("config.toml"),
            "[tools]\nrequire_approval = [\"shell\", \"file_edit\", \"file_write\", \"python_execute\"]\n",
        )
        .unwrap();
        for _ in 0..2 {
            record_relaxations_set_in_files(&state, Some(topic.id))
                .await
                .expect("reconcile");
        }
        assert_eq!(
            security_summaries(&storage).await,
            [
                "security settings saved for topic Meadow: approval prompts tightened",
                "security settings saved for the install: sandbox relaxed",
                "security settings found in the configuration file for topic Meadow: approval prompts relaxed",
            ]
        );
    }

    /// A mistyped install file, not yet in force, leaves turns running.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_install_file_that_does_not_read_leaves_turns_running() {
        let (state, storage, root) = fixture().await;
        std::fs::write(
            root.path().join("config.toml"),
            "[sandbox\nenabled = false\n",
        )
        .unwrap();
        record_relaxations_set_in_files(&state, None)
            .await
            .expect("a file not yet in force does not stop the turn");
        assert!(security_summaries(&storage).await.is_empty());
    }

    /// A topic naming a default model only its agent's catalogue supplies
    /// does not read without the agent; its turns still run.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_topic_that_does_not_read_without_its_agent_leaves_turns_running() {
        let (state, storage, root) = fixture().await;
        let topic = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "Orchard".into(),
                slug: "orchard".into(),
            },
        )
        .await
        .expect("topic");
        let topic_config = topic.location().data_dir(root.path()).join("config.toml");
        std::fs::create_dir_all(topic_config.parent().unwrap()).unwrap();
        std::fs::write(&topic_config, "[models]\ndefault = \"agent-only\"\n").unwrap();
        assert!(
            read_security_settings(&state, SettingsScope::Topic { topic_id: topic.id })
                .await
                .is_err(),
            "the topic's reading leaves the agent's catalogue out"
        );
        record_relaxations_set_in_files(&state, Some(topic.id))
            .await
            .expect("a reading that fails does not stop the turn");
        assert!(security_summaries(&storage).await.is_empty());
    }

    /// The install's file edited by hand is recorded once the edit is in
    /// force, after the restart that reloads it, and with its direction.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_install_file_edit_is_recorded_when_it_applies() {
        let (state, storage, root) = fixture().await;
        save_security_settings(
            &state,
            SettingsScope::Install,
            serde_json::from_value(serde_json::json!({"require_approval": [
                "shell", "file_edit", "file_write", "python_execute", "browser_navigate"
            ]}))
            .unwrap(),
        )
        .await
        .expect("install save");
        std::fs::write(
            root.path().join("config.toml"),
            "[tools]\nrequire_approval = [\"shell\", \"file_edit\", \"file_write\", \"python_execute\"]\n",
        )
        .unwrap();
        // Before the restart the running gateway still asks about the tool.
        record_relaxations_set_in_files(&state, None)
            .await
            .expect("reconcile");
        // The restart: the active configuration reloads from the file.
        let reloaded = swage_config::load_resolved_config_from(
            root.path(),
            &ScopeLocation::General,
            "default",
        )
        .expect("reload");
        *state.runtime_config.write().unwrap() = reloaded;
        for _ in 0..2 {
            record_relaxations_set_in_files(&state, None)
                .await
                .expect("reconcile");
        }
        assert_eq!(
            security_summaries(&storage).await,
            [
                "security settings saved for the install: approval prompts tightened",
                "security settings found in the configuration file for the install: approval prompts relaxed",
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_topic_inherits_the_install_and_its_own_override_is_attributed_to_it() {
        let (state, storage, root) = fixture().await;
        let topic = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "Orchard".into(),
                slug: "orchard".into(),
            },
        )
        .await
        .expect("topic");
        let scope = SettingsScope::Topic { topic_id: topic.id };

        // The install relaxes approvals; the topic inherits that, attributed to the install.
        save_security_settings(
            &state,
            SettingsScope::Install,
            save(SecurityOverrides {
                require_approval: Some(vec![RequireApprovalEntry::Simple("shell".into())]),
                ..Default::default()
            }),
        )
        .await
        .expect("install save");
        let inherited = read_security_settings(&state, scope.clone())
            .await
            .expect("read");
        assert!(no_overrides(&inherited.overrides));
        assert_eq!(inherited.relaxed.len(), 1);
        assert_eq!(inherited.relaxed[0].check, SecurityCheck::ApprovalPrompts);
        assert_eq!(inherited.relaxed[0].relaxed_by, SettingsScope::Install);
        assert!(inherited.relaxed[0].detail.contains("file_write"));
        assert!(!inherited.relaxed[0].detail.contains("shell"));

        // The topic turns the sandbox off for itself: attributed to the topic,
        // written to the topic's own file, and read by a turn in the topic
        // while the install stays on.
        let saved = save_security_settings(
            &state,
            scope.clone(),
            save(SecurityOverrides {
                sandbox_enabled: Some(false),
                ..Default::default()
            }),
        )
        .await
        .expect("topic save");
        assert!(!saved.effective.sandbox_enabled);
        let sandbox = saved
            .relaxed
            .iter()
            .find(|entry| entry.check == SecurityCheck::Sandbox)
            .expect("sandbox relaxation");
        assert_eq!(sandbox.relaxed_by, scope);
        assert!(
            state.active_config().sandbox.enabled,
            "the install is untouched"
        );
        let topic_file = topic.location().data_dir(root.path()).join("config.toml");
        assert!(
            std::fs::read_to_string(&topic_file)
                .expect("topic file")
                .contains("enabled = false")
        );
        let in_topic = crate::turn::load_session_config_from_root(
            root.path(),
            state.active_config(),
            &topic.location(),
            "default",
        )
        .expect("topic config");
        assert!(!in_topic.sandbox.enabled);

        let changes = storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                entity_kind: Some("security_settings".into()),
                entity_id: Some(topic.id.to_string()),
                ..Default::default()
            })
            .await
            .expect("audit read");
        assert_eq!(changes.len(), 1);
        assert_eq!(
            changes[0].metadata["new_state"]["scope"]["topic_id"],
            topic.id.to_string()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_blank_approval_entry_is_refused_and_nothing_is_written() {
        let (state, _storage, root) = fixture().await;
        let error = save_security_settings(
            &state,
            SettingsScope::Install,
            save(SecurityOverrides {
                require_approval: Some(vec![RequireApprovalEntry::Simple("  ".into())]),
                ..Default::default()
            }),
        )
        .await
        .expect_err("blank entry refused");
        assert!(error.to_string().contains("names no tool"));
        assert!(
            !root.path().join("config.toml").exists(),
            "nothing was written"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_access_gate_relaxes_for_the_install_only_and_applies_at_once() {
        let (state, storage, root) = fixture().await;
        let topic = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "Orchard".into(),
                slug: "orchard".into(),
            },
        )
        .await
        .expect("topic");
        let refused = save_security_settings(
            &state,
            SettingsScope::Topic { topic_id: topic.id },
            save(SecurityOverrides {
                access_gate: Some(AccessGateMode::Off),
                ..Default::default()
            }),
        )
        .await
        .expect_err("a topic cannot relax the gate");
        assert!(refused.to_string().contains("whole install only"));

        let relaxed = save_security_settings(
            &state,
            SettingsScope::Install,
            save(SecurityOverrides {
                access_gate: Some(AccessGateMode::Warn),
                ..Default::default()
            }),
        )
        .await
        .expect("install save");
        assert_eq!(relaxed.effective.access_gate, AccessGateMode::Warn);
        assert_eq!(relaxed.relaxed.len(), 1);
        assert_eq!(relaxed.relaxed[0].check, SecurityCheck::AccessGate);
        assert_eq!(state.active_config().server.access, AccessGateMode::Warn);
        let written = std::fs::read_to_string(root.path().join("config.toml")).expect("file");
        assert!(
            written.contains("[server]") && written.contains("access = \"warn\""),
            "{written}"
        );
        // A topic reads the install's relaxation as the install's.
        let in_topic = read_security_settings(&state, SettingsScope::Topic { topic_id: topic.id })
            .await
            .expect("topic read");
        assert_eq!(in_topic.relaxed[0].relaxed_by, SettingsScope::Install);
    }
}
