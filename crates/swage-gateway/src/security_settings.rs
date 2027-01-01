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
//! hand, and a turn also runs under its authored agent's own file, which
//! the settings surface neither reads nor writes: each turn compares the
//! scopes it runs under with what was last recorded for them — the install
//! on the checks in force, which take its file's edits at restart, a topic
//! or an agent on what its own file holds and how that affects approval
//! prompts — and records a difference once,
//! the same kind of record with the file as its source and the two readings
//! compared as its prior and new states. These records are the ones a
//! relaxation leaves: a turn run under it records only its own isolation. A write takes
//! effect for the next turn: the install's active configuration is updated
//! in place, and a topic's file is read by every turn that runs under it.
//! No write here touches tool grants: the allow and deny lists are the
//! security model, not a relaxable check.

use std::path::PathBuf;
use std::sync::Arc;

use swage_config::resolve::scoped_overlay_problems;
use swage_config::{HierarchyLevel, configuration_hierarchy};
#[cfg(test)]
use swage_core::ScopeLocation;
use swage_protocol::client::access::AccessGateMode;
use swage_protocol::client::permission::{PermissionChoice, PermissionPreset};
use swage_protocol::client::resource::WaitsForYes;
use swage_protocol::client::security_settings::{
    ChecksAfterRestart, EffectiveSecurityChecks, RelaxedCheck, SaveSecuritySettingsRequest,
    SecurityCheck, SecurityOverrides, SecuritySettingsResponse, SettingsScope,
};
use swage_protocol::client::settings::{RequireApprovalEntry, RequireApprovalOptions};

use crate::config_change::{ConfigChange, ConfigChangeCaller, record_config_change};
use crate::error::ApiError;
use crate::scope_config::{invalid_file, read_partial, write_partial};
use crate::state::AppState;

const KIND: &str = swage_tool::configuration::SECURITY_SETTINGS.kind();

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
    caller: ConfigChangeCaller<'_>,
) -> Result<SecuritySettingsResponse, ApiError> {
    let (saved, _) = save_with_previous(state, scope, request, caller).await?;
    Ok(saved)
}

/// A notice needs both sides of the actual edit, including list edits
/// merged with another window's save. Read both under the same lock.
pub(crate) async fn save_with_previous(
    state: &AppState,
    scope: SettingsScope,
    request: SaveSecuritySettingsRequest,
    caller: ConfigChangeCaller<'_>,
) -> Result<(SecuritySettingsResponse, Option<SecuritySettingsResponse>), ApiError> {
    let writer = state.config_updates.lock().await;
    save_under_lock(state, &writer, scope, request, caller).await
}

/// Setup also needs to check whether the install still awaits a choice
/// under the same lock as the save.
pub(crate) async fn save_under_lock(
    state: &AppState,
    _writer: &tokio::sync::MutexGuard<'_, ()>,
    scope: SettingsScope,
    request: SaveSecuritySettingsRequest,
    caller: ConfigChangeCaller<'_>,
) -> Result<(SecuritySettingsResponse, Option<SecuritySettingsResponse>), ApiError> {
    validate_overrides(&scope, &request)?;
    let resolved = ResolvedScope::resolve(state, &scope).await?;
    let mut files = resolved.read_files().await?;
    let before = resolved.reading_of(state, &files)?;
    let recorded = last_record(state, &resolved).await?;

    let file = resolved.file();
    let mut partial = files.pop().expect("every scope has a configuration layer");
    let stored = overrides_from_partial(&partial);
    let (request, running) = security_edits(request, &stored, &before.response, caller)?;

    let asked_as_around =
        partial.permission_preset.is_none() || request.ask_before_changes == Some(None);
    apply_overrides(&mut partial, &request);
    // A scope that names a preset asks before changes only as it says itself
    // (`swage_config::merge::ask_before_changes`), so one that begins to
    // name one is written with what the scope around it had it do.
    if asked_as_around
        && partial.permission_preset.is_some()
        && partial.ask_before_changes.is_none()
        && resolved.asks_around(state, &files)?
    {
        partial.ask_before_changes = Some(true);
    }
    resolved
        .check_saved_approvals(state, &before, recorded.as_ref(), &partial, &running)
        .await?;
    let prior = resolved.prior_reading(state, &before, recorded).await?;
    let written = overrides_from_partial(&partial);
    // A hand edit nothing had recorded yet, which this save replaces.
    let replaced = describe_replaced_edit(&prior.response.overrides, &stored, &written)?;
    files.push(partial);
    // Files that do not read together refuse the save here, before it has
    // changed anything.
    resolved.configuration_of(state, &files)?;
    if stored != written {
        let partial = files.last().expect("the edited layer was put back");
        write_partial(&file.path, &file.level, partial).await?;
    }

    if file.scope == SettingsScope::Install && running != SaveSecuritySettingsRequest::default() {
        apply_to_active_config(state, running);
    }

    // The settings are now in force, so nothing from here on is a refusal.
    // The reading is of what was written, not of the file read again, which
    // a hand edit may have broken since.
    let current = resolved.reading_of(state, &files)?;
    let as_recorded = recorded_settings(&prior)? == recorded_settings(&current)?
        && prior.response.overrides == current.response.overrides;
    let (prior, change) = match (as_recorded, replaced) {
        (true, None) => return Ok((current.response, None)),
        (true, Some(replaced)) => (&before, replaced),
        (false, replaced) => {
            let change = [Some(describe_change(&prior, &current)), replaced];
            (
                &prior,
                change.into_iter().flatten().collect::<Vec<_>>().join("; "),
            )
        }
    };
    let _ = state
        .broadcast
        .send(swage_protocol::client::websocket::ServerEvent::SettingsChanged);
    let (source, session_id) = caller.audit_fields();
    end_yeses_to_what_is_listed(state, &file.scope, prior, &current, source).await?;
    hold_kept_processes(state, &file.scope, prior, &current).await;
    record_config_change(
        state,
        ConfigChange {
            entity_kind: KIND,
            entity_id: &resolved.entity_id(),
            action: "save_security_settings",
            source,
            session_id,
            summary: &format!(
                "security settings saved for {}: {change}",
                resolved.describe()
            ),
            prior_state: Some(prior.record()?),
            new_state: Some(current.record()?),
        },
    )
    .await?;
    Ok((current.response, Some(before.response)))
}

/// End the yeses given before to what `current` has wait for the person's yes
/// and `prior` did not, and have what `prior` alone had wait no longer.
/// `prior` is the reading last recorded: a file can have
/// been edited by hand since, and what it lists counts from when Swage reads
/// it.
async fn end_yeses_to_what_is_listed(
    state: &AppState,
    scope: &SettingsScope,
    prior: &Reading,
    current: &Reading,
    source: &str,
) -> Result<(), ApiError> {
    let entries = |reading: &Reading| reading.response.effective.waits_for_yes.clone();
    let before = entries(prior);
    let mut entries = entries(current);
    let mut off = before.clone();
    off.retain(|entry| !entries.contains(entry));
    let mut tools_off = prior.gated_tools.clone();
    tools_off.retain(|tool| !current.gated_tools.contains(tool));
    crate::turn::access::listed::take_off_the_list(state, scope, &off, &tools_off);
    entries.retain(|entry| !before.contains(entry));
    let mut tools = current.gated_tools.clone();
    tools.retain(|tool| !prior.gated_tools.contains(tool));
    // Some of a tool's actions can wait before the person names the tool,
    // which has every call of it wait.
    let named_before = prior.tools_named_for_approval(state);
    for tool in current.tools_named_for_approval(state) {
        if !named_before.contains(&tool) && !tools.contains(&tool) {
            tools.push(tool);
        }
    }
    crate::turn::access::listed::put_on_the_list(state, scope, entries, tools, source).await
}

/// Hold the plugin processes kept for the scope's sessions to its settings,
/// where the change is to what such a process may reach.
async fn hold_kept_processes(
    state: &AppState,
    scope: &SettingsScope,
    prior: &Reading,
    current: &Reading,
) {
    use crate::plugin::process::{LimitsChangedFor, limits_changed};

    let reach = |reading: &Reading| {
        let checks = &reading.response.effective;
        (
            checks.sandbox_enabled,
            checks.sandbox_network,
            checks.local_sockets.clone(),
            checks.egress_hosts.clone(),
        )
    };
    if reach(prior) == reach(current) {
        return;
    }
    let whose = match scope {
        SettingsScope::Topic { topic_id }
        | SettingsScope::Agent {
            topic_id: Some(topic_id),
            ..
        } => LimitsChangedFor::Topic(*topic_id),
        SettingsScope::Install | SettingsScope::Agent { topic_id: None, .. } => {
            LimitsChangedFor::Everywhere
        }
    };
    limits_changed(state, whose).await;
}

/// Record, once, a change to the scopes a turn runs under that the audit
/// trail does not yet hold: a `config.toml` edited by hand rather than saved
/// here. The scopes are the install, the turn's topic when it has settings
/// of its own, and the turn's authored agent, whose own file overlays them.
/// The install is compared on the checks in force, and a topic or an agent
/// on its own overrides — what its file holds — each with the last record
/// for it, or, with none, with the reading it had before its file held
/// anything; so a scope that only inherits adds nothing, and a save made
/// here is not recorded twice. A difference is recorded as a save is: the
/// reading compared against and the reading now are its prior and new
/// states, and its summary names the way each check moved between them.
pub(crate) async fn record_relaxations_set_in_files(
    state: &AppState,
    topic_id: Option<uuid::Uuid>,
    agent_id: &str,
) -> Result<(), swage_core::GatewayError> {
    let topic = match topic_id {
        Some(id) => state
            .topic_store
            .get(id)
            .await?
            .ok_or(swage_core::GatewayError::TopicNotFound { id })?,
        None => state.topic_store.general_scope().await?,
    };
    let resolved = ResolvedScope::from_location(state, Some(topic), Some(agent_id));
    let _config_update = state.config_updates.lock().await;
    for end in 1..=resolved.files.len() {
        let scope = resolved.prefix(end);
        record_file_change(state, &scope)
            .await
            .map_err(|error| swage_core::GatewayError::ConfigError(error.to_string()))?;
    }
    Ok(())
}

/// Record, once, the install's checks in force as the gateway starts with
/// them, where the audit trail does not yet hold them — so a relaxation set
/// by hand is on record before requests outside any turn use it, and an
/// unchanged restart adds nothing.
pub(crate) async fn record_install_settings_in_force(
    state: &AppState,
) -> Result<(), swage_core::GatewayError> {
    let _config_update = state.config_updates.lock().await;
    let resolved = ResolvedScope::from_location(state, None, None);
    record_file_change(state, &resolved)
        .await
        .map_err(|error| swage_core::GatewayError::ConfigError(error.to_string()))
}

/// A vanished bundle would turn its approval rule into a rule for just
/// the label. Keep the previous reading until the rule or file is fixed.
fn protect_approval_bundles(
    before: &Bundles,
    still_defined: impl Fn(&str) -> bool,
    previous: &[RequireApprovalEntry],
    approvals: &[RequireApprovalEntry],
) -> Result<(), ApiError> {
    for entry in approvals {
        let name = entry.tool_name();
        if before.contains_key(name)
            && !still_defined(name)
            && previous.iter().any(|prior| prior.tool_name() == name)
        {
            return Err(ApiError::validation(format!(
                "The tools in bundle '{name}' still need your approval. Restore the bundle or change the rule that names it in Settings → Security or in tools.require_approval in config.toml."
            )));
        }
    }
    Ok(())
}

async fn record_file_change(state: &AppState, resolved: &ResolvedScope) -> Result<(), ApiError> {
    // A scope whose settings do not read here — an install file mistyped
    // while the gateway runs, not in force until a restart that reports it —
    // is left for a turn that can read it: the turn runs on the
    // configuration it resolved for itself, and only a record that cannot
    // be written stops it.
    let current = match resolved.reading(state).await {
        Ok(reading) => reading,
        Err(error) => {
            tracing::warn!(%error, scope = %resolved.describe(), "security settings do not read; compared once they do");
            return Ok(());
        }
    };
    let entity_id = resolved.entity_id();
    let recorded = last_record(state, resolved).await?;
    current.protect_approvals(
        recorded.as_ref(),
        &current.response.effective.require_approval,
    )?;
    let prior = resolved.prior_reading(state, &current, recorded).await?;
    if recorded_settings(&prior)? == recorded_settings(&current)? {
        return Ok(());
    }
    let scope = &resolved.file().scope;
    end_yeses_to_what_is_listed(state, scope, &prior, &current, "config_file").await?;
    hold_kept_processes(state, scope, &prior, &current).await;
    record_config_change(
        state,
        ConfigChange {
            entity_kind: KIND,
            entity_id: &entity_id,
            action: "read_security_settings_file",
            source: "config_file",
            session_id: None,
            summary: &format!(
                "security settings found in the configuration file for {}: {}",
                resolved.describe(),
                describe_change(&prior, &current)
            ),
            prior_state: Some(prior.record()?),
            new_state: Some(current.record()?),
        },
    )
    .await?;
    Ok(())
}

async fn last_record(
    state: &AppState,
    resolved: &ResolvedScope,
) -> Result<Option<RecordedReading>, ApiError> {
    state
        .storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            entity_kind: Some(KIND.into()),
            entity_id: Some(resolved.entity_id()),
            event_kind: Some("configuration_change".into()),
            limit: 1,
            ..Default::default()
        })
        .await
        .map_err(storage_error)?
        .into_iter()
        .next()
        .map(|event| read_record(event.metadata["new_state"].clone()))
        .transpose()
}

/// A reading as a record holds it. Records are never rewritten, and those
/// of 0.1.0 say nothing of what commands may reach or are given, nor those of
/// 0.2.0 and 0.3.0 of the sites the browser opens without asking or of what
/// waits for the person's yes: each such list reads as empty, but the last as
/// the list Swage ships with, so what the configuration already sets is
/// recorded as the gateway first starts with it. None of them says anything of
/// asking before changes, but as the preset that read without acting, which is
/// read as a configuration file's is. What a restart would then have changed
/// says nothing of the checks in force, and is left out.
fn read_record(mut recorded: serde_json::Value) -> Result<RecordedReading, ApiError> {
    if let Some(recorded) = recorded.as_object_mut() {
        recorded.remove("after_restart");
    }
    for settings in ["effective", "overrides"] {
        if recorded[settings]["permission_preset"]
            == swage_config::validation::RETIRED_READ_ONLY_PRESET
        {
            recorded[settings]["permission_preset"] = serde_json::json!("workspace");
            recorded[settings]["ask_before_changes"] = serde_json::json!(true);
        }
    }
    if let Some(effective) = recorded["effective"].as_object_mut() {
        effective
            .entry("ask_before_changes")
            .or_insert(serde_json::json!(false));
        for list in [
            "local_sockets",
            "egress_hosts",
            "browser_hosts",
            "environment_passthrough",
        ] {
            effective
                .entry(list)
                .or_insert_with(|| serde_json::json!([]));
        }
        effective
            .entry("waits_for_yes")
            .or_insert_with(|| serde_json::json!(WaitsForYes::shipped()));
    }
    serde_json::from_value(recorded).map_err(snapshot_error)
}

fn recorded_settings(reading: &Reading) -> Result<serde_json::Value, ApiError> {
    if reading.response.scope == SettingsScope::Install {
        serde_json::to_value((
            &reading.response.effective,
            &reading.bundles,
            &reading.gated_tools,
        ))
    } else {
        // An inherited rule can start or stop using a local definition
        // even if the tools it prompts for have not changed.
        let approvals = reading
            .response
            .effective
            .require_approval
            .iter()
            .map(RequireApprovalEntry::tool_name)
            .filter(|name| reading.bundles.contains_key(*name))
            .collect::<std::collections::BTreeSet<_>>();
        serde_json::to_value((
            &reading.response.overrides,
            approvals,
            &reading.gated_tools,
            reading.local_grants,
            reading.skip_override(),
            &reading.bundles,
            reading.recorded_distances(),
        ))
    }
    .map_err(snapshot_error)
}

/// A scope's reading beside what produced it: the tools a turn in it asks
/// about, bundles expanded, each scope's own overrides from the install
/// inward, ending with this scope's, and the bundles the scope defines or
/// names in its own approval rules. The record keeps the prompts and
/// definitions in force at the time, even if grants change later.
struct Reading {
    response: SecuritySettingsResponse,
    gated_tools: Vec<String>,
    local_grants: bool,
    layers: Vec<SecurityLayer>,
    bundles: Bundles,
    inherited: BundleDistances,
}

// How many files outward a rule looks for its definition. A local
// definition has distance zero and needs no entry.
type BundleDistances = std::collections::BTreeMap<String, usize>;

struct SecurityLayer {
    scope: SettingsScope,
    overrides: SecurityOverrides,
    skip_questions: Option<bool>,
}

type Bundles = std::collections::BTreeMap<String, Vec<String>>;

/// What a record of a scope's security settings holds: the reading, and
/// the bundles it defined or named for approval when it was taken.
#[derive(serde::Serialize, serde::Deserialize)]
struct RecordedReading {
    #[serde(flatten)]
    response: SecuritySettingsResponse,
    approval_bundles: Bundles,
    // Earlier records have no snapshot of the prompts the grants reached.
    gated_tools: Option<Vec<String>>,
    #[serde(default)]
    local_grants: bool,
    #[serde(default)]
    inherited: BundleDistances,
    skip_questions: Option<bool>,
}

impl Reading {
    fn protect_approvals(
        &self,
        recorded: Option<&RecordedReading>,
        approvals: &[RequireApprovalEntry],
    ) -> Result<(), ApiError> {
        let Some(prior) = recorded else { return Ok(()) };
        // A reset can inherit both the same rule and its definition.
        // Falling back to a more distant definition loses the nearer one.
        protect_approval_bundles(
            &prior.approval_bundles,
            |name| match self.inherited.get(name) {
                Some(distance) => {
                    *distance <= prior.inherited.get(name).copied().unwrap_or_default()
                }
                None => self.bundles.contains_key(name),
            },
            &prior.response.effective.require_approval,
            approvals,
        )
    }

    // A scope which inherits both the rule and its bundle leaves the
    // record of that definition to the scope that supplied the rule.
    fn recorded_distances(&self) -> BundleDistances {
        self.inherited
            .iter()
            .filter(|(name, _)| self.bundles.contains_key(*name))
            .map(|(name, distance)| (name.clone(), *distance))
            .collect()
    }

    /// The tools its approval rules name, bundles expanded, so that every
    /// call of each waits.
    fn tools_named_for_approval(&self, state: &AppState) -> std::collections::BTreeSet<String> {
        let rules = swage_config::ToolPermissionConfig {
            require_approval: self.response.effective.require_approval.clone(),
            bundles: self.bundles.clone(),
            ..Default::default()
        };
        crate::turn::tools_named_for_approval(&rules, &state.tool_names())
    }

    fn skip_override(&self) -> Option<bool> {
        self.layers.last().and_then(|layer| layer.skip_questions)
    }

    fn record(&self) -> Result<serde_json::Value, ApiError> {
        serde_json::to_value(RecordedReading {
            response: self.response.clone(),
            approval_bundles: self.bundles.clone(),
            gated_tools: Some(self.gated_tools.clone()),
            local_grants: self.local_grants,
            inherited: self.recorded_distances(),
            skip_questions: self.skip_override(),
        })
        .map_err(snapshot_error)
    }
}

/// The tools a turn under `config` with `checks` in force asks about before
/// each call, sorted, each with how long its question waits, as a turn's
/// dispatcher decides them
/// (`swage_tool::dispatch::enforced_approvals`): those an approval entry
/// names, bundles expanded, even if the turn must name a tool to obtain it.
/// The default preset concerns new sessions, while these approval checks
/// also apply to existing Workspace sessions. The preset change has its
/// own audit entry.
fn gated_tools(
    state: &AppState,
    config: &swage_config::ResolvedConfig,
    checks: &EffectiveSecurityChecks,
    install: &swage_config::ToolPermissionConfig,
) -> Vec<RequireApprovalEntry> {
    let skip_questions = checks.questions_skipped && !checks.ask_before_changes;
    let session = swage_tool::session_policy::SessionPolicy {
        preset: PermissionPreset::Workspace,
        ask_before_changes: false,
        sandbox_enabled: checks.sandbox_enabled,
        skip_questions,
        allow_unanswered_unattended: skip_questions,
    };
    let policy = swage_tool::session_policy::TurnCallPolicy {
        session,
        attendance: swage_tool::session_policy::TurnAttendance::Attended,
        sandboxed: session.requests_sandbox(),
    };
    let mut rules = config.runtime.tools.permissions.clone();
    rules.require_approval.clone_from(&checks.require_approval);
    let grants = crate::turn::expanded_permissions(&rules, install, &state.tool_names());
    swage_tool::dispatch::enforced_approvals(&grants, Some(&policy), &registered_tools(state))
        .into_iter()
        .map(|entry| {
            if entry.timeout_secs.is_none() && entry.timeout_policy.is_none() {
                return RequireApprovalEntry::Simple(entry.tool_name);
            }
            RequireApprovalEntry::WithOptions(RequireApprovalOptions {
                tool: entry.tool_name,
                timeout: entry.timeout_secs,
                timeout_policy: entry.timeout_policy,
            })
        })
        .collect()
}

fn tool_names(entries: &[RequireApprovalEntry]) -> Vec<String> {
    entries
        .iter()
        .map(|entry| entry.tool_name().to_owned())
        .collect()
}

/// The tools turns run with, as the settings account weighs them.
fn registered_tools(state: &AppState) -> Vec<Arc<dyn swage_tool::tool::Tool>> {
    let dispatcher = state.active_tool_dispatcher();
    let registry = dispatcher.registry();
    registry
        .list()
        .into_iter()
        .filter_map(|name| registry.get(name))
        .collect()
}

#[derive(Clone)]
struct ScopeFile {
    scope: SettingsScope,
    level: HierarchyLevel,
    path: PathBuf,
}

/// What a scope's sessions run under, each layer's own overrides, the
/// bundles the scope defines, how far out the others lie, and whether it
/// sets grants of its own.
type ScopeConfiguration = (
    swage_config::ResolvedConfig,
    Vec<SecurityLayer>,
    Bundles,
    BundleDistances,
    bool,
);

struct ResolvedScope {
    files: Vec<ScopeFile>,
    /// The topic's name, for the change summary.
    topic_name: Option<String>,
}

impl ResolvedScope {
    async fn resolve(state: &AppState, scope: &SettingsScope) -> Result<Self, ApiError> {
        let (topic_id, agent) = match scope {
            SettingsScope::Install => (None, None),
            SettingsScope::Topic { topic_id } => (Some(*topic_id), None),
            SettingsScope::Agent { topic_id, agent_id } => (*topic_id, Some(agent_id.as_str())),
        };
        let topic = match topic_id {
            Some(id) => {
                let topic = state
                    .topic_store
                    .get(id)
                    .await
                    .map_err(storage_error)?
                    .ok_or_else(|| ApiError::not_found("topic", id))?;
                Some(topic)
            }
            None if agent.is_some() => Some(
                state
                    .topic_store
                    .general_scope()
                    .await
                    .map_err(storage_error)?,
            ),
            None => None,
        };
        Ok(Self::from_location(state, topic, agent))
    }

    fn from_location(
        state: &AppState,
        topic: Option<swage_storage::Topic>,
        agent: Option<&str>,
    ) -> Self {
        let hierarchy = match &topic {
            Some(topic) => configuration_hierarchy(&state.config_root, &topic.location(), agent),
            None => swage_config::resolve::installation_hierarchy(&state.config_root),
        };
        let files = hierarchy
            .into_iter()
            .map(|(level, dir)| {
                let scope = match level {
                    HierarchyLevel::Global => SettingsScope::Install,
                    HierarchyLevel::Topic => SettingsScope::Topic {
                        topic_id: topic.as_ref().expect("topic layer has a topic").id,
                    },
                    HierarchyLevel::Agent => SettingsScope::Agent {
                        topic_id: topic.as_ref().and_then(|topic| topic.client_topic_id()),
                        agent_id: agent.expect("agent layer has an agent").to_owned(),
                    },
                };
                ScopeFile {
                    scope,
                    level,
                    path: dir.join("config.toml"),
                }
            })
            .collect();
        Self {
            files,
            topic_name: topic.map(|topic| topic.display_name().to_owned()),
        }
    }

    fn file(&self) -> &ScopeFile {
        self.files
            .last()
            .expect("every scope has a configuration layer")
    }

    fn prefix(&self, end: usize) -> Self {
        Self {
            files: self.files[..end].to_vec(),
            topic_name: self.topic_name.clone(),
        }
    }

    fn entity_id(&self) -> String {
        match &self.file().scope {
            SettingsScope::Install => "install".to_owned(),
            SettingsScope::Topic { topic_id } => topic_id.to_string(),
            SettingsScope::Agent { topic_id, agent_id } => format!(
                "{}/agents/{agent_id}",
                topic_id.map_or_else(|| "install".to_owned(), |id| id.to_string())
            ),
        }
    }

    fn describe(&self) -> String {
        let topic = self.topic_name.as_ref().map(|name| format!("topic {name}"));
        match (&self.file().scope, topic) {
            (SettingsScope::Agent { agent_id, .. }, None) => format!("agent {agent_id}"),
            (SettingsScope::Agent { agent_id, .. }, Some(topic)) => {
                format!("agent {agent_id} in {topic}")
            }
            (SettingsScope::Topic { .. }, Some(topic)) => topic,
            _ => "the install".to_owned(),
        }
    }

    /// Check the lists that would take effect now and after a restart.
    /// A cleared override restores the enclosing list. A hand edit of the
    /// install file only affects the latter reading.
    async fn check_saved_approvals(
        &self,
        state: &AppState,
        before: &Reading,
        recorded: Option<&RecordedReading>,
        edited: &swage_config::PartialConfig,
        running: &SaveSecuritySettingsRequest,
    ) -> Result<(), ApiError> {
        use swage_protocol::client::runtime_settings::PartialToolPermissionConfig;
        let mut active = state.active_config().runtime.tools.permissions;
        let edit = edited
            .runtime
            .tools
            .as_ref()
            .map(|tools| tools.permissions.clone())
            .unwrap_or_default();
        let saved = if self.file().scope == SettingsScope::Install {
            if let Some(approvals) = &running.require_approval {
                active.require_approval = approvals
                    .clone()
                    .unwrap_or_else(|| shipped_defaults().require_approval);
            }
            edit.resolve()
        } else {
            // Only topics and the install can be edited on this route.
            let global = read_partial(&self.files[0].path, &HierarchyLevel::Global).await?;
            let on_disk = global
                .runtime
                .tools
                .unwrap_or_default()
                .resolve()
                .permissions;
            active = PartialToolPermissionConfig::from(active)
                .overlay(edit.clone())
                .resolve();
            PartialToolPermissionConfig::from(on_disk)
                .overlay(edit)
                .resolve()
        };
        before.protect_approvals(recorded, &active.require_approval)?;
        // Even a new rule must still find its definition at restart.
        protect_approval_bundles(
            &active.bundles,
            |name| saved.bundles.contains_key(name),
            &active.require_approval,
            &saved.require_approval,
        )
    }

    /// The scope as it reads now: effective checks through the cascade, the
    /// scope's own file, and the relaxations each attributed to the scope
    /// whose setting caused it.
    async fn read(&self, state: &AppState) -> Result<SecuritySettingsResponse, ApiError> {
        Ok(self.reading(state).await?.response)
    }

    async fn reading(&self, state: &AppState) -> Result<Reading, ApiError> {
        self.reading_of(state, &self.read_files().await?)
    }

    /// Each layer's own file, from the install inward.
    async fn read_files(&self) -> Result<Vec<swage_config::PartialConfig>, ApiError> {
        let mut files = Vec::with_capacity(self.files.len());
        for file in &self.files {
            files.push(read_partial(&file.path, &file.level).await?);
        }
        Ok(files)
    }

    /// The scope as it reads with `files` holding what its layers' files
    /// do. Its own overrides and what a restart would change come from the
    /// same reading of them, so the two never tell of different edits.
    fn reading_of(
        &self,
        state: &AppState,
        files: &[swage_config::PartialConfig],
    ) -> Result<Reading, ApiError> {
        let (config, layers, mut bundles, inherited, local_grants) =
            self.configuration_of(state, files)?;
        let mut effective = checks_of(&config);
        // A bypass the gateway started with holds until it stops, whatever
        // the file says since.
        effective.questions_skipped |= state.config.dangerously_skip_permissions;
        let asked_about = gated_tools(
            state,
            &config,
            &effective,
            &state.active_config().runtime.tools.permissions,
        );
        // A topic's or an agent's file is in force as it stands.
        let after_restart = if let [install] = files {
            let written = swage_config::merge::resolve(install.clone());
            let checks = checks_of(&written);
            let tools_asked_about =
                gated_tools(state, &written, &checks, &written.runtime.tools.permissions);
            (checks != effective || tools_asked_about != asked_about).then_some(
                ChecksAfterRestart {
                    checks,
                    tools_asked_about,
                },
            )
        } else {
            None
        };
        let gated_tools = tool_names(&asked_about);
        let relaxed = relaxations(
            &effective,
            &gated_tools,
            &layers,
            state.config.dangerously_skip_permissions,
        );
        let overrides = layers
            .last()
            .map(|layer| layer.overrides.clone())
            .unwrap_or_default();
        // A topic or agent can name a bundle from an enclosing file.
        // Keep that meaning alongside its own rule so a later hand edit
        // removing the inherited bundle is visible at this scope too.
        for entry in overrides.require_approval.iter().flatten() {
            let name = entry.tool_name();
            if let Some(members) = config.runtime.tools.permissions.bundles.get(name) {
                bundles
                    .entry(name.to_owned())
                    .or_insert_with(|| members.clone());
            }
        }
        Ok(Reading {
            response: SecuritySettingsResponse {
                available_tools: available_tools(state, &config),
                scope: self.file().scope.clone(),
                effective,
                overrides,
                relaxed,
                tools_asked_about: Some(asked_about),
                after_restart,
            },
            gated_tools,
            local_grants,
            layers,
            inherited,
            bundles,
        })
    }

    /// Whether the scope this one lies within asks before changes, `outer`
    /// holding what its layers' files do. Nothing lies around the install,
    /// and its default is not to.
    fn asks_around(
        &self,
        state: &AppState,
        outer: &[swage_config::PartialConfig],
    ) -> Result<bool, ApiError> {
        if outer.is_empty() {
            return Ok(false);
        }
        let (config, ..) = self.prefix(outer.len()).configuration_of(state, outer)?;
        Ok(config.ask_before_changes)
    }

    async fn configuration(&self, state: &AppState) -> Result<ScopeConfiguration, ApiError> {
        self.configuration_of(state, &self.read_files().await?)
    }

    /// Overlay the scoped files on the running install and retain each
    /// file's own overrides for attribution. Catalogue references are checked
    /// when selecting a model for the full turn, where an agent's file can
    /// complete the topic's catalogue.
    fn configuration_of(
        &self,
        state: &AppState,
        files: &[swage_config::PartialConfig],
    ) -> Result<ScopeConfiguration, ApiError> {
        let active = state.active_config();
        let mut layers = Vec::with_capacity(self.files.len());
        let mut chain = vec![swage_config::PartialConfig::from(active.clone())];
        for (file, partial) in self.files.iter().zip(files) {
            layers.push(SecurityLayer {
                scope: file.scope.clone(),
                overrides: overrides_from_partial(partial),
                skip_questions: partial.dangerously_skip_permissions,
            });
            if file.level != HierarchyLevel::Global {
                chain.push(partial.clone());
                let problems = scoped_overlay_problems(&chain, &file.path);
                if !problems.is_empty() {
                    return Err(invalid_file(problems));
                }
            }
        }
        let own = chain.last().and_then(|own| own.runtime.tools.as_ref());
        let bundles = own
            .and_then(|tools| tools.permissions.bundles.clone())
            .unwrap_or_default();
        let grants_overridden = chain.len() > 1
            && own.is_some_and(|tools| {
                tools.permissions.allow.is_some() || tools.permissions.deny.is_some()
            });
        // Keep every visible definition for the check before a save or
        // turn, including rules the scope is about to inherit.
        let mut inherited = BundleDistances::new();
        for (distance, layer) in chain.iter().rev().enumerate().skip(1) {
            if let Some(outer) = layer
                .runtime
                .tools
                .as_ref()
                .and_then(|tools| tools.permissions.bundles.as_ref())
            {
                for name in outer.keys().filter(|name| !bundles.contains_key(*name)) {
                    inherited.entry(name.clone()).or_insert(distance);
                }
            }
        }
        let config = if chain.len() == 1 {
            active
        } else {
            swage_config::merge::resolve(swage_config::merge::merge_chain(chain))
        };
        let rules = &config.runtime.tools.permissions;
        let local_grants = grants_overridden
            || rules
                .allow
                .iter()
                .chain(&rules.deny)
                .any(|name| bundles.contains_key(name));
        Ok((config, layers, bundles, inherited, local_grants))
    }

    /// The reading a hand edit is described from. For the install, its last
    /// record, or the shipped defaults before it has one. For a topic or an
    /// agent, the overrides of its last record (none before it has one) over
    /// the scope it lies within as that reads now: what the enclosing scope
    /// changed since is that scope's own move, recorded there, and is not
    /// said again of this one. For prompts this also accounts for the
    /// scope's grants and the bundles an inherited rule uses here.
    async fn prior_reading(
        &self,
        state: &AppState,
        current: &Reading,
        recorded: Option<RecordedReading>,
    ) -> Result<Reading, ApiError> {
        let install = self.files.len() == 1;
        let RecordedReading {
            response,
            approval_bundles: bundles,
            inherited,
            gated_tools: prompts,
            local_grants,
            skip_questions,
        } = recorded.unwrap_or_else(|| RecordedReading {
            response: SecuritySettingsResponse {
                available_tools: current.response.available_tools.clone(),
                scope: self.file().scope.clone(),
                effective: shipped_defaults(),
                overrides: SecurityOverrides::default(),
                relaxed: Vec::new(),
                tools_asked_about: None,
                after_restart: None,
            },
            approval_bundles: if install {
                swage_config::ToolPermissionConfig::default().bundles
            } else {
                Bundles::new()
            },
            inherited: BundleDistances::new(),
            gated_tools: None,
            local_grants: false,
            skip_questions: None,
        });
        if install {
            return Ok(Reading {
                gated_tools: prompts.unwrap_or_else(|| {
                    let mut config = state.active_config();
                    config
                        .runtime
                        .tools
                        .permissions
                        .bundles
                        .clone_from(&bundles);
                    tool_names(&gated_tools(
                        state,
                        &config,
                        &response.effective,
                        &config.runtime.tools.permissions,
                    ))
                }),
                layers: vec![SecurityLayer {
                    scope: SettingsScope::Install,
                    overrides: response.overrides.clone(),
                    skip_questions,
                }],
                response,
                inherited,
                bundles,
                local_grants,
            });
        }
        let overrides = response.overrides;
        let enclosing = self.prefix(self.files.len() - 1).reading(state).await?;
        let base = &enclosing.response.effective;
        // Rebase checks the scope merely inherits. Where its grants,
        // approval list or bundles contribute, keep the actual earlier
        // prompts, including when an outer rule starts using a local bundle.
        let local_approval = overrides.require_approval.is_some()
            || skip_questions.is_some()
            || local_grants
            || response
                .effective
                .require_approval
                .iter()
                .chain(&base.require_approval)
                .any(|entry| bundles.contains_key(entry.tool_name()));
        let approvals = if local_approval {
            &response.effective
        } else {
            base
        };
        let effective = EffectiveSecurityChecks {
            sandbox_enabled: overrides.sandbox_enabled.unwrap_or(base.sandbox_enabled),
            sandbox_network: overrides.sandbox_network.unwrap_or(base.sandbox_network),
            require_approval: approvals.require_approval.clone(),
            // The access gate is the install's alone.
            access_gate: base.access_gate,
            permission_preset: overrides
                .permission_preset
                .unwrap_or(base.permission_preset),
            waits_for_yes: overrides
                .waits_for_yes
                .clone()
                .unwrap_or_else(|| base.waits_for_yes.clone()),
            ask_before_changes: swage_config::merge::ask_before_changes(
                Some(base.ask_before_changes),
                overrides.permission_preset,
                overrides.ask_before_changes,
            )
            .unwrap_or(false),
            questions_skipped: approvals.questions_skipped,
            local_sockets: overrides
                .local_sockets
                .clone()
                .unwrap_or_else(|| base.local_sockets.clone()),
            egress_hosts: overrides
                .egress_hosts
                .clone()
                .unwrap_or_else(|| base.egress_hosts.clone()),
            browser_hosts: overrides
                .browser_hosts
                .clone()
                .unwrap_or_else(|| base.browser_hosts.clone()),
            // The install's alone, as the access gate is.
            environment_passthrough: base.environment_passthrough.clone(),
        };
        let ask_changes_skip =
            effective.questions_skipped && effective.ask_before_changes != base.ask_before_changes;
        let (gated_tools, tools_asked_about) = if !local_approval && !ask_changes_skip {
            (enclosing.gated_tools, enclosing.response.tools_asked_about)
        } else if let Some(prompts) = prompts {
            (prompts, response.tools_asked_about)
        } else {
            // For pre-snapshot records use the scope's available grants
            // and the definitions the record did keep.
            let (mut config, ..) = self.configuration(state).await?;
            config
                .runtime
                .tools
                .permissions
                .bundles
                .extend(bundles.clone());
            let asked_about = gated_tools(
                state,
                &config,
                &effective,
                &state.active_config().runtime.tools.permissions,
            );
            (tool_names(&asked_about), Some(asked_about))
        };
        let mut layers = enclosing.layers;
        layers.push(SecurityLayer {
            scope: self.file().scope.clone(),
            overrides: overrides.clone(),
            skip_questions,
        });
        let relaxed = relaxations(
            &effective,
            &gated_tools,
            &layers,
            state.config.dangerously_skip_permissions,
        );
        Ok(Reading {
            response: SecuritySettingsResponse {
                available_tools: current.response.available_tools.clone(),
                scope: self.file().scope.clone(),
                effective,
                overrides,
                relaxed,
                tools_asked_about,
                after_restart: None,
            },
            gated_tools,
            local_grants,
            layers,
            inherited,
            bundles,
        })
    }
}

/// The approval picker also takes bundles, including those inherited at this scope.
fn available_tools(state: &AppState, config: &swage_config::ResolvedConfig) -> Vec<String> {
    let mut names = crate::settings::choices::available_tool_names(state);
    names.extend(config.runtime.tools.permissions.bundles.keys().cloned());
    names.into_iter().collect()
}

/// The security checks as `config` sets them.
fn checks_of(config: &swage_config::ResolvedConfig) -> EffectiveSecurityChecks {
    EffectiveSecurityChecks {
        sandbox_enabled: config.sandbox.enabled,
        sandbox_network: config.sandbox.network,
        require_approval: config.runtime.tools.permissions.require_approval.clone(),
        access_gate: config.server.access,
        permission_preset: config.permission_preset,
        waits_for_yes: config.waits_for_yes.to_vec(),
        ask_before_changes: config.ask_before_changes,
        questions_skipped: config.dangerously_skip_permissions,
        local_sockets: config.sandbox.local_sockets.clone(),
        egress_hosts: config.sandbox.egress_hosts.clone(),
        browser_hosts: config.runtime.tools.browser.allow_hosts.clone(),
        environment_passthrough: config.sandbox.environment_passthrough.clone(),
    }
}

/// The shipped defaults every relaxation is measured against.
fn shipped_defaults() -> EffectiveSecurityChecks {
    let sandbox = swage_config::SandboxConfig::default();
    let permissions = swage_config::ToolPermissionConfig::default();
    EffectiveSecurityChecks {
        sandbox_enabled: sandbox.enabled,
        sandbox_network: sandbox.network,
        require_approval: permissions.require_approval,
        access_gate: swage_config::ServerConfig::default().access,
        permission_preset: Default::default(),
        waits_for_yes: WaitsForYes::shipped(),
        ask_before_changes: false,
        questions_skipped: false,
        local_sockets: sandbox.local_sockets,
        egress_hosts: sandbox.egress_hosts,
        browser_hosts: swage_config::BrowserToolConfig::default().allow_hosts,
        environment_passthrough: sandbox.environment_passthrough,
    }
}

/// Each check standing below the shipped default, attributed to the scope
/// whose own setting put it there: the innermost of `layers` — each scope's
/// own overrides from the install inward — that sets the field.
fn relaxations(
    effective: &EffectiveSecurityChecks,
    gated_tools: &[String],
    layers: &[SecurityLayer],
    install_skips_questions: bool,
) -> Vec<RelaxedCheck> {
    let defaults = shipped_defaults();
    let relaxed_by = |sets: fn(&SecurityOverrides) -> bool| -> SettingsScope {
        layers
            .iter()
            .rev()
            .find(|layer| sets(&layer.overrides))
            .map(|layer| layer.scope.clone())
            // No file sets it, yet it differs from the default: the install's
            // running configuration, from its command line, put it there.
            .unwrap_or(SettingsScope::Install)
    };
    let mut relaxed = Vec::new();
    if defaults.sandbox_enabled && !effective.sandbox_enabled {
        relaxed.push(RelaxedCheck {
            check: SecurityCheck::Sandbox,
            relaxed_by: relaxed_by(|overrides| overrides.sandbox_enabled.is_some()),
            detail: "The sandbox is off: shell, Python, and file tools run without it.".into(),
        });
    }
    let missing: Vec<&str> = defaults
        .require_approval
        .iter()
        .map(RequireApprovalEntry::tool_name)
        .filter(|tool| !gated_tools.iter().any(|gated| gated == tool))
        .collect();
    if effective.questions_skipped {
        let scope = if install_skips_questions {
            SettingsScope::Install
        } else {
            layers
                .iter()
                .rev()
                .find(|layer| layer.skip_questions == Some(true))
                .map(|layer| layer.scope.clone())
                .unwrap_or(SettingsScope::Install)
        };
        relaxed.push(RelaxedCheck {
            check: SecurityCheck::ApprovalPrompts,
            relaxed_by: scope,
            detail:
                "Approval, folder, site, and keep-change prompts are skipped in this scope. Denied \
                 tools stay denied, and acting or posting in your place still asks each time \
                 (reading for you does not unless Ask before changes is on and it is listed for \
                 approval). Sessions with Ask before changes on skip no prompts from this \
                 setting: they still ask before each change, for keep-change confirmations, and \
                 for any tool, folder, or site prompt their preset requires (including reads)."
                    .into(),
        });
    } else if !missing.is_empty() {
        relaxed.push(RelaxedCheck {
            check: SecurityCheck::ApprovalPrompts,
            relaxed_by: relaxed_by(|overrides| overrides.require_approval.is_some()),
            detail: format!(
                "Approval prompts are off for: {}. Sessions with Ask before changes on still ask \
                 before each change.",
                missing.join(", ")
            ),
        });
    }
    if PermissionPreset::NEW_INSTALL.is_narrower_than(effective.permission_preset) {
        relaxed.push(RelaxedCheck {
            check: SecurityCheck::SessionPreset,
            relaxed_by: relaxed_by(|overrides| overrides.permission_preset.is_some()),
            detail: format!(
                "New sessions start with {}.",
                PermissionChoice {
                    preset: effective.permission_preset,
                    ask_before_changes: effective.ask_before_changes,
                }
                .describe()
            ),
        });
    }
    let no_longer_waits = names_left_out(&defaults.waits_for_yes, &effective.waits_for_yes);
    if !no_longer_waits.is_empty() {
        relaxed.push(RelaxedCheck {
            check: SecurityCheck::WaitsForYes,
            relaxed_by: relaxed_by(|overrides| overrides.waits_for_yes.is_some()),
            detail: format!(
                "Agents using Gets what it needs or No limits, but asks about the short list can \
                 access these without asking: {}.",
                no_longer_waits.join(", ")
            ),
        });
    }
    // A list that says what commands have beyond the shipped default is a
    // check relaxed, though the page also shows the list: a reader told that
    // every shipped check is in force takes it that commands reach nothing
    // of the kind. The sockets do nothing while the sandbox is off, which is
    // then the relaxation that is told.
    if effective.sandbox_enabled && !effective.local_sockets.is_empty() {
        relaxed.push(RelaxedCheck {
            check: SecurityCheck::LocalSockets,
            relaxed_by: relaxed_by(|overrides| overrides.local_sockets.is_some()),
            detail: format!(
                "Sandboxed commands can connect to these local sockets (services listening on \
                 them run outside the sandbox): {}.",
                effective.local_sockets.join(", ")
            ),
        });
    }
    if !effective.environment_passthrough.is_empty() {
        relaxed.push(RelaxedCheck {
            check: SecurityCheck::CommandEnvironment,
            // The install's alone, set in its configuration file.
            relaxed_by: SettingsScope::Install,
            detail: format!(
                "Commands started for agents receive these gateway environment variables: {}.",
                effective.environment_passthrough.join(", ")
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
                    "Non-local requests without a token are allowed and logged.".into()
                }
                _ => "Non-local requests are allowed without a token.".into(),
            },
        });
    }
    relaxed
}

/// The names on `list` that `other` leaves out.
fn names_left_out(list: &[WaitsForYes], other: &[WaitsForYes]) -> Vec<String> {
    list.iter()
        .filter(|entry| !other.contains(entry))
        .map(ToString::to_string)
        .collect()
}

/// What a save did to the checks, each named with the way it moved. The
/// approval prompts move by the tools a turn asks about (`*_gated`, bundles
/// expanded), so a tool outside the shipped list counts, and a bundle in
/// place of the tools it holds is no move at all. The sandbox's network is
/// named with what it was and is, and a list of what commands may reach or
/// are given with what joined and left it.
fn describe_change(prior: &Reading, current: &Reading) -> String {
    let (prior_gated, current_gated) = (&prior.gated_tools, &current.gated_tools);
    let (prior, current) = (&prior.response, &current.response);
    let mut changes: Vec<String> = [
        SecurityCheck::Sandbox,
        SecurityCheck::ApprovalPrompts,
        SecurityCheck::AccessGate,
        SecurityCheck::SessionPreset,
        SecurityCheck::WaitsForYes,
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
            // Told below with what joined and left the list.
            SecurityCheck::LocalSockets | SecurityCheck::CommandEnvironment => return None,
            SecurityCheck::SessionPreset => {
                let relaxed_by =
                    |relaxed: &Option<RelaxedCheck>| relaxed.as_ref().map(|r| r.relaxed_by.clone());
                if prior.effective.permission_preset == current.effective.permission_preset
                    && relaxed_by(&before) == relaxed_by(&after)
                {
                    // Asking before changes alone moved, named below.
                    return None;
                }
                let by_freedom = || {
                    let (prior, current) = (
                        prior.effective.permission_preset,
                        current.effective.permission_preset,
                    );
                    Some(if prior.is_narrower_than(current) {
                        std::cmp::Ordering::Less
                    } else {
                        std::cmp::Ordering::Greater
                    })
                };
                if let Some(movement) = relaxation_movement(before, after, by_freedom) {
                    movement
                } else if prior.effective.permission_preset != current.effective.permission_preset {
                    return Some(format!(
                        "{} changed from “{}” to “{}”",
                        check_name(check),
                        prior.effective.permission_preset.describe(),
                        current.effective.permission_preset.describe()
                    ));
                } else {
                    return None;
                }
            }
            // Named one by one, since moving one thing on or off is the
            // whole of most changes to the list.
            SecurityCheck::WaitsForYes => {
                let (before, after) = (
                    &prior.effective.waits_for_yes,
                    &current.effective.waits_for_yes,
                );
                let moved: Vec<String> = [
                    ("now waits for a yes", names_left_out(after, before)),
                    ("no longer waits for a yes", names_left_out(before, after)),
                ]
                .into_iter()
                .filter(|(_, names)| !names.is_empty())
                .map(|(now, names)| format!("{} {now}", names.join(" and ")))
                .collect();
                return (!moved.is_empty()).then(|| moved.join(", "));
            }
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
                let skip = current.effective.questions_skipped;
                if prior.effective.questions_skipped != skip {
                    let movement = relaxation_movement(before, after, || {
                        use std::cmp::Ordering;
                        Some(if skip {
                            Ordering::Less
                        } else {
                            Ordering::Greater
                        })
                    })?;
                    return Some(format!("{} {movement}", check_name(check)));
                }
                let asked = |tools: &[String]| -> std::collections::BTreeSet<String> {
                    tools.iter().cloned().collect()
                };
                let (asked_before, asked_after) = (asked(prior_gated), asked(current_gated));
                if asked_before == asked_after {
                    // Nothing is asked either side, but whether that is a
                    // relaxation — questions skipped — can still move.
                    return relaxation_movement(before, after, || None)
                        .map(|movement| format!("{} {movement}", check_name(check)));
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
    let (before, after) = (&prior.effective, &current.effective);
    if before.ask_before_changes != after.ask_before_changes {
        changes.push(format!(
            "asking before changes turned {}",
            if after.ask_before_changes {
                "on"
            } else {
                "off"
            }
        ));
    }
    if before.sandbox_network != after.sandbox_network {
        changes.push(format!(
            "sandbox network changed from {} to {}",
            network_name(before.sandbox_network),
            network_name(after.sandbox_network)
        ));
    }
    changes.extend(
        [
            ("local sockets", &before.local_sockets, &after.local_sockets),
            (
                "hosts reached without asking",
                &before.egress_hosts,
                &after.egress_hosts,
            ),
            (
                "sites the browser opens without asking",
                &before.browser_hosts,
                &after.browser_hosts,
            ),
            (
                "variables passed to commands",
                &before.environment_passthrough,
                &after.environment_passthrough,
            ),
        ]
        .into_iter()
        .filter_map(|(name, before, after)| describe_list_change(name, before, after)),
    );
    if changes.is_empty() {
        return "no check relaxed or restored".to_owned();
    }
    changes.join(", ")
}

/// How a save replaced what a scope's file held by hand, each setting by the
/// name it has there: from `stored`, where that is not as `recorded`, to
/// `written`. Nothing where it replaced no such edit.
fn describe_replaced_edit(
    recorded: &SecurityOverrides,
    stored: &SecurityOverrides,
    written: &SecurityOverrides,
) -> Result<Option<String>, ApiError> {
    let value = |held| serde_json::to_value(held).map_err(snapshot_error);
    let (recorded, stored, written) = (value(recorded)?, value(stored)?, value(written)?);
    let names: std::collections::BTreeSet<_> = [&recorded, &stored, &written]
        .into_iter()
        .filter_map(|held| held.as_object())
        .flat_map(|held| held.keys())
        .collect();
    let told = |held: &serde_json::Value| match held {
        serde_json::Value::Null => "nothing".to_owned(),
        held => held.to_string(),
    };
    let changes: Vec<_> = names
        .into_iter()
        .map(String::as_str)
        .filter(|name| stored[*name] != recorded[*name] && stored[*name] != written[*name])
        .map(|name| {
            format!(
                "{name} changed from {} to {}",
                told(&stored[name]),
                told(&written[name])
            )
        })
        .collect();
    Ok((!changes.is_empty()).then(|| format!("in its configuration file, {}", changes.join(", "))))
}

/// What joined and left the list called `name`, or nothing where it holds
/// the same entries.
fn describe_list_change(name: &str, before: &[String], after: &[String]) -> Option<String> {
    let missing_from = |other: &[String], list: &[String]| {
        list.iter()
            .filter(|entry| !other.contains(entry))
            .cloned()
            .collect::<Vec<_>>()
            .join(" and ")
    };
    let moves: Vec<_> = [
        ("added", missing_from(before, after)),
        ("removed", missing_from(after, before)),
    ]
    .into_iter()
    .filter(|(_, entries)| !entries.is_empty())
    .map(|(verb, entries)| format!("{verb} {entries}"))
    .collect();
    (!moves.is_empty()).then(|| format!("{name} {}", moves.join(" and ")))
}

/// The sandbox's network as a record's summary names it: the word its
/// setting takes.
fn network_name(network: swage_config::SandboxNetwork) -> &'static str {
    match network {
        swage_config::SandboxNetwork::Open => "open",
        swage_config::SandboxNetwork::None => "none",
        swage_config::SandboxNetwork::Proxy => "proxy",
    }
}

/// A check as a record's summary names it.
fn check_name(check: SecurityCheck) -> &'static str {
    match check {
        SecurityCheck::Sandbox => "sandbox",
        SecurityCheck::ApprovalPrompts => "approval prompts",
        SecurityCheck::AccessGate => "access gate",
        SecurityCheck::SessionPreset => "session preset",
        SecurityCheck::WaitsForYes => "what waits for a yes",
        SecurityCheck::LocalSockets => "local sockets",
        SecurityCheck::CommandEnvironment => "command environment",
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
fn overrides_from_partial(partial: &swage_config::PartialConfig) -> SecurityOverrides {
    SecurityOverrides {
        sandbox_enabled: partial.sandbox.as_ref().and_then(|sandbox| sandbox.enabled),
        sandbox_network: partial.sandbox.as_ref().and_then(|sandbox| sandbox.network),
        require_approval: partial
            .runtime
            .tools
            .as_ref()
            .and_then(|tools| tools.permissions.require_approval.clone()),
        access_gate: partial.server.as_ref().and_then(|server| server.access),
        permission_preset: partial.permission_preset,
        waits_for_yes: partial.waits_for_yes.clone(),
        ask_before_changes: partial.ask_before_changes,
        local_sockets: partial
            .sandbox
            .as_ref()
            .and_then(|sandbox| sandbox.local_sockets.clone()),
        egress_hosts: partial
            .sandbox
            .as_ref()
            .and_then(|sandbox| sandbox.egress_hosts.clone()),
        browser_hosts: partial
            .runtime
            .tools
            .as_ref()
            .and_then(|tools| tools.browser.as_ref()?.allow_hosts.clone()),
    }
}

/// The page omits untouched controls. A supplied choice applies to both
/// destinations, even when one already has it. A list with a baseline
/// carries only the changes from the entries shown on the page.
fn security_edits(
    mut file: SaveSecuritySettingsRequest,
    stored: &SecurityOverrides,
    before: &SecuritySettingsResponse,
    caller: ConfigChangeCaller<'_>,
) -> Result<(SaveSecuritySettingsRequest, SaveSecuritySettingsRequest), ApiError> {
    let read = file.list_baseline.take().unwrap_or_default();
    let mut running = file.clone();
    let install = before.scope == SettingsScope::Install;
    // A missing install override starts from shipped defaults after a
    // restart, even if the gateway still holds a list removed by hand.
    // Topics already run on their own file over the live installation.
    let defaults = shipped_defaults();
    let inherited = if install {
        &defaults
    } else {
        &before.effective
    };
    macro_rules! merge {
        ($field:ident, $key:expr) => {
            // HTTP clients may replace a whole list. A tool call always
            // describes an edit, including when it resets the override.
            if caller.made_by_an_agent() && file.$field.is_some() && read.$field.is_none() {
                return Err(ApiError::validation(format!(
                    "The original list is missing from list_baseline.{}.",
                    stringify!($field)
                )));
            }
            if let (Some(original), Some(edit)) = (read.$field, &mut file.$field) {
                let current = stored.$field.as_ref().unwrap_or(&inherited.$field);
                // Where the file holds no list, a reading gives the one that
                // runs. A hand edit can leave that apart from the default the
                // file now stands for, and the edit is still of what was read.
                let read_as_running = install
                    && stored.$field.is_none()
                    && original == before.effective.$field;
                if let Some(entries) = edit {
                    if install {
                        running.$field = Some(Some(edited_list(
                            &original,
                            entries,
                            &before.effective.$field,
                            $key,
                            false,
                        )?));
                    }
                    *entries = edited_list(&original, entries, current, $key, read_as_running)?;
                } else if current != &original && !read_as_running {
                    // A reset removes the override the person saw. The
                    // running list can legitimately differ from that one.
                    return Err(ApiError::conflict(
                        "The list changed elsewhere. Reload and review it before resetting to inherited settings.".into(),
                    ));
                }
            }
        };
    }
    merge!(require_approval, RequireApprovalEntry::tool_name);
    merge!(waits_for_yes, |entry| entry);
    merge!(local_sockets, String::as_str);
    merge!(egress_hosts, String::as_str);
    merge!(browser_hosts, String::as_str);
    Ok((file, running))
}

/// The changes from `original` to `edited`, made to `current`. An entry that
/// `current` holds otherwise than `original` was changed by someone else and
/// refuses the edit, unless `settles` says the edit is to decide it.
fn edited_list<T: Clone + PartialEq, K: PartialEq + std::fmt::Display + ?Sized>(
    original: &[T],
    edited: &[T],
    current: &[T],
    key: fn(&T) -> &K,
    settles: bool,
) -> Result<Vec<T>, ApiError> {
    if original == current {
        return Ok(edited.to_vec());
    }
    let mut result = current.to_vec();
    for old in original {
        let next = edited.iter().find(|entry| key(entry) == key(old));
        if next == Some(old) {
            continue;
        }
        let present = result.iter().position(|entry| key(entry) == key(old));
        match (present, next) {
            (Some(index), Some(entry))
                if settles || &result[index] == old || &result[index] == entry =>
            {
                result[index] = entry.clone();
            }
            (Some(index), None) if settles || &result[index] == old => {
                result.remove(index);
            }
            (None, Some(entry)) if settles => result.push(entry.clone()),
            (None, None) => {}
            _ => {
                return Err(ApiError::conflict(format!(
                    "The rule for '{}' changed elsewhere. Reload and review the list before saving.",
                    key(old)
                )));
            }
        }
    }
    for added in edited {
        if !original.iter().any(|entry| key(entry) == key(added)) && !result.contains(added) {
            if let Some(held) = result.iter_mut().find(|entry| key(entry) == key(added)) {
                if settles {
                    *held = added.clone();
                    continue;
                }
                return Err(ApiError::conflict(format!(
                    "A different rule for '{}' was added elsewhere. Reload before saving.",
                    key(added)
                )));
            }
            result.push(added.clone());
        }
    }
    Ok(result)
}

/// Apply supplied overrides to the scope's partial configuration. Omission
/// preserves the stored setting; explicit null clears it.
fn apply_overrides(
    partial: &mut swage_config::PartialConfig,
    overrides: &SaveSecuritySettingsRequest,
) {
    if let Some(enabled) = overrides.sandbox_enabled {
        partial.sandbox.get_or_insert_with(Default::default).enabled = enabled;
    }
    if let Some(network) = overrides.sandbox_network {
        partial.sandbox.get_or_insert_with(Default::default).network = network;
    }
    if let Some(sockets) = &overrides.local_sockets {
        partial
            .sandbox
            .get_or_insert_with(Default::default)
            .local_sockets = sockets.clone();
    }
    if let Some(hosts) = &overrides.egress_hosts {
        partial
            .sandbox
            .get_or_insert_with(Default::default)
            .egress_hosts = hosts.clone();
    }
    if partial.sandbox.as_ref().is_some_and(|sandbox| {
        sandbox.enabled.is_none()
            && sandbox.allow_degraded_execution.is_none()
            && sandbox.network.is_none()
            && sandbox.egress_hosts.is_none()
            && sandbox.environment_passthrough.is_none()
            && sandbox.local_sockets.is_none()
    }) {
        partial.sandbox = None;
    }
    if let Some(entries) = &overrides.require_approval {
        partial
            .runtime
            .tools
            .get_or_insert_with(Default::default)
            .permissions
            .require_approval = entries.clone();
    }
    if let Some(hosts) = &overrides.browser_hosts {
        partial
            .runtime
            .tools
            .get_or_insert_with(Default::default)
            .browser
            .get_or_insert_with(Default::default)
            .allow_hosts = hosts.clone();
    }
    if let Some(preset) = overrides.permission_preset {
        partial.permission_preset = preset;
    }
    if let Some(list) = &overrides.waits_for_yes {
        partial.waits_for_yes = list.clone();
    }
    if let Some(ask) = overrides.ask_before_changes {
        partial.ask_before_changes = ask;
    }
    if let Some(access) = overrides.access_gate {
        partial.server.get_or_insert_with(Default::default).access = access;
    }
    if partial.server.as_ref().is_some_and(|server| {
        server.host.is_none() && server.port.is_none() && server.access.is_none()
    }) {
        partial.server = None;
    }
}

/// Only a change to what runs advances the running revision. A file-only
/// change can still have written or cleared an override for the next start.
fn apply_to_active_config(state: &AppState, saved: SaveSecuritySettingsRequest) {
    let mut config = state
        .runtime_config
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let defaults = shipped_defaults();
    let mut changed = false;
    macro_rules! apply {
        ($field:ident, $target:expr) => {
            if let Some(value) = saved.$field {
                let next = value.unwrap_or(defaults.$field);
                if $target != next {
                    $target = next;
                    changed = true;
                }
            }
        };
    }
    apply!(sandbox_enabled, config.sandbox.enabled);
    apply!(sandbox_network, config.sandbox.network);
    apply!(local_sockets, config.sandbox.local_sockets);
    apply!(egress_hosts, config.sandbox.egress_hosts);
    apply!(
        require_approval,
        config.runtime.tools.permissions.require_approval
    );
    apply!(browser_hosts, config.runtime.tools.browser.allow_hosts);
    apply!(permission_preset, config.permission_preset);
    apply!(waits_for_yes, config.waits_for_yes.0);
    apply!(ask_before_changes, config.ask_before_changes);
    apply!(access_gate, config.server.access);
    if changed {
        config.revision += 1;
    }
}

fn validate_overrides(
    scope: &SettingsScope,
    overrides: &SaveSecuritySettingsRequest,
) -> Result<(), ApiError> {
    if let SettingsScope::Agent { .. } = scope {
        return Err(ApiError::validation(
            "Agent security settings must be edited in the agent's config file; Settings only saves installation and topic settings.".into(),
        ));
    }
    if overrides.access_gate.is_some() && *scope != SettingsScope::Install {
        return Err(ApiError::validation(
            "The access gate applies to the whole installation and cannot be changed per topic."
                .into(),
        ));
    }
    if let Some(Some(entries)) = &overrides.require_approval
        && let Some(blank) = entries
            .iter()
            .find(|entry| entry.tool_name().trim().is_empty())
    {
        return Err(ApiError::validation(format!(
            "An approval entry is missing a tool name: {blank:?}"
        )));
    }
    for socket in overrides.local_sockets.iter().flatten().flatten() {
        check_local_socket(socket)?;
    }
    for host in overrides.egress_hosts.iter().flatten().flatten() {
        check_egress_host(host)?;
    }
    for host in overrides.browser_hosts.iter().flatten().flatten() {
        check_browser_host(host)?;
    }
    Ok(())
}

/// A socket entry that could never name one is refused rather than kept to
/// do nothing.
fn check_local_socket(entry: &str) -> Result<(), ApiError> {
    if entry.trim() != entry || !(entry.starts_with('/') || entry.starts_with("~/")) {
        return Err(ApiError::validation(format!(
            "Local socket paths must be absolute or start with ~/: {entry:?}"
        )));
    }
    Ok(())
}

/// A host entry is matched against a destination's host alone, so one with
/// anything else in it would match nothing.
fn check_egress_host(entry: &str) -> Result<(), ApiError> {
    let name = entry.strip_prefix("*.").unwrap_or(entry);
    let address = name.parse::<std::net::Ipv6Addr>().is_ok();
    if name.is_empty()
        || (!address && name.contains(|c: char| c.is_whitespace() || "/:*@".contains(c)))
    {
        return Err(ApiError::validation(format!(
            "Enter a hostname such as github.com or *.github.com without a scheme, port, or path: {entry:?}"
        )));
    }
    Ok(())
}

/// The browser compares an entry with the whole host of the address it is
/// opening, so one an address could not hold would match nothing.
fn check_browser_host(entry: &str) -> Result<(), ApiError> {
    let as_an_address_holds_it = url::Host::parse(entry).map(|host| host.to_string());
    if entry.contains('*')
        || !as_an_address_holds_it.is_ok_and(|host| host.eq_ignore_ascii_case(entry))
    {
        return Err(ApiError::validation(format!(
            "Enter a full hostname such as wiki.example.com or 192.168.1.20 without a scheme, port, path, or *: {entry:?}"
        )));
    }
    Ok(())
}

fn storage_error(error: swage_core::StorageError) -> ApiError {
    ApiError::from(swage_core::GatewayError::from(error))
}

fn snapshot_error(error: impl std::fmt::Display) -> ApiError {
    ApiError::internal(format!("invalid security settings: {error}"))
}

/// Read a scope's own file using the configuration resolver.
#[cfg(test)]
mod tests {
    mod bundle_tests;
    use std::sync::Arc;

    use swage_storage::store::{ApprovalStore, AuditStore, TopicStore};
    use swage_storage::{NewTopic, SqliteStorage, Storage};

    use super::*;

    async fn save_security_settings(
        state: &AppState,
        scope: SettingsScope,
        request: SaveSecuritySettingsRequest,
    ) -> Result<SecuritySettingsResponse, ApiError> {
        super::save_security_settings(state, scope, request, ConfigChangeCaller::OPERATOR_HTTP)
            .await
    }

    /// The agent ordinary sessions run as.
    const AGENT: &str = "gateway";

    async fn fixture() -> (AppState, Arc<SqliteStorage>, tempfile::TempDir) {
        fixture_with_tools(vec![]).await
    }

    async fn fixture_with_tools(
        tools: Vec<Arc<dyn crate::tool::Tool>>,
    ) -> (AppState, Arc<SqliteStorage>, tempfile::TempDir) {
        let root = tempfile::tempdir().expect("config root");
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let config = swage_config::ResolvedConfig::default();
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![]))
                as Arc<dyn swage_provider::LlmProvider>,
            config,
            crate::tool::ToolDispatcher::allow_all(tools),
            None,
            root.path().to_path_buf(),
        );
        (state, storage, root)
    }

    /// Dispatch through the tool schema and permission check with the
    /// grant and session a call from an authorised agent carries.
    async fn granted_tool(
        state: &AppState,
        storage: &Arc<SqliteStorage>,
    ) -> (
        crate::tool::ToolDispatcher,
        crate::tool_executor::GatewayToolContext,
    ) {
        use swage_storage::store::SessionStore;
        use swage_tool::{context::MockToolContext, permission::PermissionConfig};

        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let base = MockToolContext::new(AGENT, session.id.to_string());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let context = crate::tool_executor::GatewayToolContext::new(&base, tx, storage.clone())
            .with_app_state(Some(state.clone()));
        let mut registry = crate::tool::ToolRegistry::default();
        registry
            .register_builtin(Arc::new(
                crate::tool::security_settings::SecuritySettingsTool,
            ))
            .unwrap();
        let dispatcher = crate::tool::ToolDispatcher::new(
            Arc::new(registry),
            PermissionConfig {
                allow: vec![KIND.into()],
                ..Default::default()
            },
            Arc::default(),
            swage_tool::rate_limit::RateLimitConfig::default(),
            Arc::default(),
            false,
        );
        (dispatcher, context)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn security_tool_requires_the_original_of_every_edited_or_reset_list() {
        use serde_json::{Value, json};
        let (state, storage, root) = fixture().await;
        let (dispatcher, context) = granted_tool(&state, &storage).await;
        let call = |args| dispatcher.dispatch(KIND, args, &context, AGENT);
        for scope in ["install", "topic"] {
            let read = json!({"action":"read", "scope":scope});
            let before = call(read.clone()).await.unwrap().result;
            let padded =
                json!({"action":"read", "scope":scope, "list_baseline":{}, "egress_hosts":[]});
            assert_eq!(call(padded).await.unwrap().result, before);
            for field in [
                "egress_hosts",
                "local_sockets",
                "require_approval",
                "waits_for_yes",
            ] {
                for edit in [json!([]), Value::Null] {
                    let mut args = json!({"action":"save", "scope":scope, "sandbox_enabled":false, (field):edit});
                    let error = call(args.clone()).await.unwrap_err().to_string();
                    assert!(error.contains(&format!("list_baseline.{field}")), "{error}");

                    // Even a valid first list cannot authorise a blind second one.
                    let other = if field == "egress_hosts" {
                        "local_sockets"
                    } else {
                        "egress_hosts"
                    };
                    args[other] = json!([]);
                    args["list_baseline"] = json!({(other):[]});
                    let error = call(args).await.unwrap_err().to_string();
                    assert!(error.contains(&format!("list_baseline.{field}")), "{error}");
                }
            }
            assert_eq!(call(read).await.unwrap().result, before);
        }
        assert!(!root.path().join("config.toml").exists());
        assert!(!root.path().join("general/config.toml").exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn editing_what_waits_keeps_sites_another_editor_listed() {
        use serde_json::json;
        for scope in ["install", "topic"] {
            let (state, storage, _root) = fixture().await;
            let (dispatcher, context) = granted_tool(&state, &storage).await;
            let call = |args| dispatcher.dispatch(KIND, args, &context, AGENT);
            let read = json!({"action":"read", "scope":scope});
            let first = call(read.clone()).await.unwrap().result;
            let baseline = &first["effective"]["waits_for_yes"];
            let save = |list| {
                json!({"action":"save","scope":scope,
                "list_baseline":{"waits_for_yes":baseline}, "waits_for_yes":list})
            };
            let mut current = baseline.clone();
            current
                .as_array_mut()
                .unwrap()
                .push(json!("site:bank.example"));
            call(save(current)).await.unwrap();
            // A second editor clears the entries originally displayed.
            let saved = call(save(json!([]))).await.unwrap().result;
            assert_eq!(
                saved["effective"]["waits_for_yes"],
                json!(["site:bank.example"])
            );
            // An old reset must not erase the other editor's changes either.
            assert!(call(save(serde_json::Value::Null)).await.is_err());
            assert_eq!(
                call(read).await.unwrap().result["overrides"]["waits_for_yes"],
                json!(["site:bank.example"])
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn security_tool_keeps_pending_lists_separate_and_resets_the_read_overrides() {
        use serde_json::json;
        let (state, storage, root) = fixture().await;
        let (dispatcher, context) = granted_tool(&state, &storage).await;
        let call = |args| dispatcher.dispatch(KIND, args, &context, AGENT);
        let initial = call(json!({"action":"read","scope":"install"}))
            .await
            .unwrap()
            .result;
        let effective = &initial["effective"];
        call(json!({
            "action":"save", "scope":"install",
            "list_baseline":{
                "local_sockets":effective["local_sockets"],"egress_hosts":effective["egress_hosts"],
                "require_approval":effective["require_approval"]
            },
            "local_sockets":["/live"], "egress_hosts":["live.test"], "require_approval":["shell"]
        }))
        .await
        .unwrap();
        std::fs::write(root.path().join("config.toml"),
            "[sandbox]\nlocal_sockets = ['/pending']\negress_hosts = ['pending.test']\n[tools]\nrequire_approval = ['file_write']\n").unwrap();
        let read = call(json!({"action":"read","scope":"install"}))
            .await
            .unwrap()
            .result;
        let saved = call(json!({
            "action":"save", "scope":"install", "list_baseline":read["overrides"],
            "local_sockets":["/pending","/new"], "egress_hosts":["pending.test","new.test"],
            "require_approval":["file_write","file_read"]
        }))
        .await
        .unwrap()
        .result;
        assert_eq!(
            saved["effective"]["local_sockets"],
            json!(["/live", "/new"])
        );
        assert_eq!(
            saved["effective"]["egress_hosts"],
            json!(["live.test", "new.test"])
        );
        assert_eq!(
            saved["effective"]["require_approval"],
            json!(["shell", "file_read"])
        );
        let loaded = swage_config::load_running_config_from(root.path()).unwrap();
        assert_eq!(loaded.sandbox.local_sockets, ["/pending", "/new"]);
        assert_eq!(loaded.sandbox.egress_hosts, ["pending.test", "new.test"]);
        assert_eq!(
            json!(loaded.runtime.tools.permissions.require_approval),
            json!(["file_write", "file_read"])
        );
        let reset = call(json!({
            "action":"save","scope":"install","list_baseline":saved["overrides"],
            "local_sockets":null,"egress_hosts":null,"require_approval":null
        }))
        .await
        .unwrap()
        .result;
        assert_eq!(reset["overrides"], json!({}));
        assert_eq!(reset["effective"], initial["effective"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn security_tool_refuses_a_stale_timeout_or_reset_without_changing_other_settings() {
        use serde_json::json;
        let (state, storage, _root) = fixture().await;
        let (dispatcher, context) = granted_tool(&state, &storage).await;
        let call = |args| dispatcher.dispatch(KIND, args, &context, AGENT);
        for scope in ["topic", "install"] {
            let old = call(json!({
                "action":"save", "scope":scope, "list_baseline":{"require_approval":[]},
                "require_approval":[{"tool":"shell","timeout":12,"timeout_policy":"interrupt"}]
            }))
            .await
            .unwrap()
            .result;
            let latest = call(json!({
                "action":"save", "scope":scope, "list_baseline":old["overrides"],
                "require_approval":[{"tool":"shell","timeout":12,"timeout_policy":"reject"}]
            }))
            .await
            .unwrap()
            .result;
            for edit in [
                json!([{"tool":"shell","timeout":24,"timeout_policy":"interrupt"}]),
                json!(null),
            ] {
                let error = call(json!({
                    "action":"save", "scope":scope, "list_baseline":old["overrides"],
                    "require_approval":edit, "sandbox_enabled":false
                }))
                .await
                .unwrap_err()
                .to_string();
                assert!(error.contains("changed elsewhere"), "{error}");
                assert_eq!(
                    call(json!({"action":"read", "scope":scope}))
                        .await
                        .unwrap()
                        .result,
                    latest
                );
            }
            let updated = call(json!({
                "action":"save", "scope":scope, "list_baseline":latest["overrides"],
                "require_approval":[{"tool":"shell","timeout":24,"timeout_policy":"reject"}]
            }))
            .await
            .unwrap()
            .result;
            assert_eq!(updated["effective"]["require_approval"][0]["timeout"], 24);
            assert_eq!(
                updated["effective"]["require_approval"][0]["timeout_policy"],
                "reject"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unchanged_security_saves_leave_the_file_and_revision_alone() {
        let (state, storage, root) = fixture().await;
        let topic = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "Notes".into(),
                slug: "notes".into(),
            },
        )
        .await
        .unwrap();
        for (scope, path) in [
            (SettingsScope::Install, root.path().join("config.toml")),
            (
                SettingsScope::Topic { topic_id: topic.id },
                topic.location().data_dir(root.path()).join("config.toml"),
            ),
        ] {
            let revision = state.active_config().revision;
            save_security_settings(&state, scope.clone(), Default::default())
                .await
                .unwrap();
            assert!(!path.exists());
            let body = "# hand edited\n[sandbox]\nenabled=false\n";
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, body).unwrap();
            save_security_settings(&state, scope, Default::default())
                .await
                .unwrap();
            assert_eq!(std::fs::read_to_string(path).unwrap(), body);
            assert_eq!(state.active_config().revision, revision);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_explicit_choice_equal_to_the_running_check_survives_restart() {
        let (state, _, root) = fixture().await;
        let path = root.path().join("config.toml");
        std::fs::write(&path, "[sandbox]\nenabled = false\n").unwrap();
        let scope = SettingsScope::Install;
        let read = read_security_settings(&state, scope.clone()).await.unwrap();
        assert!(read.effective.sandbox_enabled);
        assert_eq!(read.overrides.sandbox_enabled, Some(false));
        let revision = state.active_config().revision;
        let saved = save_security_settings(
            &state,
            scope,
            save(SecurityOverrides {
                sandbox_enabled: Some(true),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        assert_eq!(saved.overrides.sandbox_enabled, Some(true));
        assert!(saved.effective.sandbox_enabled);
        assert_eq!(state.active_config().revision, revision);
        assert!(
            swage_config::load_running_config_from(root.path())
                .unwrap()
                .sandbox
                .enabled
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn list_edits_preserve_different_running_and_pending_entries_until_reset() {
        use serde_json::json;
        let (state, _, root) = fixture().await;
        let save_lists = |body| {
            save_security_settings(
                &state,
                SettingsScope::Install,
                serde_json::from_value(body).unwrap(),
            )
        };
        save_lists(json!({"local_sockets":["/live"], "egress_hosts":["live.test"], "require_approval":["shell"]})).await.unwrap();
        // A hand edit replaces one list and removes the other overrides.
        let path = root.path().join("config.toml");
        std::fs::write(&path, "[sandbox]\nlocal_sockets = ['/pending']\n").unwrap();
        let saved = save_lists(json!({
            "list_baseline":{"local_sockets":["/pending"], "egress_hosts":["live.test"], "require_approval":["shell"]},
            "local_sockets":["/pending","/new"], "egress_hosts":["live.test","new.test"], "require_approval":["shell","file_write"]
        })).await.unwrap();
        assert_eq!(saved.effective.local_sockets, ["/live", "/new"]);
        assert_eq!(saved.effective.egress_hosts, ["live.test", "new.test"]);
        assert_eq!(
            json!(saved.effective.require_approval),
            json!(["shell", "file_write"])
        );
        let loaded = swage_config::load_running_config_from(root.path()).unwrap();
        assert_eq!(loaded.sandbox.local_sockets, ["/pending", "/new"]);
        assert_eq!(loaded.sandbox.egress_hosts, ["new.test"]);
        assert_eq!(
            json!(loaded.runtime.tools.permissions.require_approval),
            json!(["file_write"])
        );

        let reset = save_lists(json!({"list_baseline":saved.overrides, "local_sockets":null,"egress_hosts":null,"require_approval":null})).await.unwrap();
        assert!(no_overrides(&reset.overrides));
        assert!(reset.effective.local_sockets.is_empty());
        assert!(reset.effective.egress_hosts.is_empty());
        assert!(reset.effective.require_approval.is_empty());
    }

    /// The file holds no list, so a reading gives the one that still runs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_list_removed_by_hand_can_be_edited_and_reset_from_a_fresh_reading() {
        use serde_json::json;
        for reset in [true, false] {
            let (state, storage, root) = fixture().await;
            let (dispatcher, context) = granted_tool(&state, &storage).await;
            let call = |args| dispatcher.dispatch(KIND, args, &context, AGENT);
            let install = |body| {
                let request = serde_json::from_value(body).unwrap();
                save_security_settings(&state, SettingsScope::Install, request)
            };
            install(json!({
                "local_sockets":["/live"], "egress_hosts":["live.test"],
                "require_approval":[{"tool":"shell","timeout":12}, "file_write"]
            }))
            .await
            .unwrap();
            let path = root.path().join("config.toml");
            std::fs::write(&path, "").unwrap();
            let read = call(json!({"action":"read","scope":"install"}))
                .await
                .unwrap()
                .result;
            assert_eq!(read["overrides"], json!({}));
            let lists = |of: &serde_json::Value| {
                json!({
                    "local_sockets": of["local_sockets"], "egress_hosts": of["egress_hosts"],
                    "require_approval": of["require_approval"]
                })
            };
            let baseline = lists(&read["effective"]);
            let mut save = json!({"action":"save","scope":"install","list_baseline":baseline});
            let edit = if reset {
                json!({"local_sockets":null,"egress_hosts":null,"require_approval":null})
            } else {
                json!({"local_sockets":[],"egress_hosts":["live.test","new.test"],
                    "require_approval":[{"tool":"shell","timeout":24}]})
            };
            save.as_object_mut()
                .unwrap()
                .extend(edit.as_object().unwrap().clone());
            let saved = call(save).await.unwrap().result;
            let loaded = swage_config::load_running_config_from(root.path()).unwrap();
            if reset {
                assert_eq!(
                    lists(&saved["effective"]),
                    lists(&json!(shipped_defaults()))
                );
                assert_eq!(saved["overrides"], json!({}));
                assert_eq!(saved.get("after_restart"), None);
                continue;
            }
            assert_eq!(
                lists(&saved["effective"]),
                json!({"local_sockets":[],"egress_hosts":["live.test","new.test"],
                    "require_approval":[{"tool":"shell","timeout":24,"timeout_policy":null}]})
            );
            assert!(loaded.sandbox.local_sockets.is_empty());
            assert_eq!(loaded.sandbox.egress_hosts, ["new.test"]);
            let approvals = json!(loaded.runtime.tools.permissions.require_approval);
            let written = approvals.as_array().unwrap();
            assert!(
                written.contains(&json!({"tool":"shell","timeout":24,"timeout_policy":null})),
                "{approvals}"
            );
            assert!(!written.contains(&json!("file_write")), "{approvals}");
            // The person's hand edit since this reading stands.
            std::fs::write(&path, "[sandbox]\negress_hosts=['theirs.test']\n").unwrap();
            let stale = json!({"action":"save","scope":"install",
                "list_baseline":{"egress_hosts":["live.test","new.test"]},"egress_hosts":null});
            let error = call(stale).await.unwrap_err().to_string();
            assert!(error.contains("changed elsewhere"), "{error}");
        }
    }

    /// A save that takes a hand edit back changes what a restart loads,
    /// though what runs and what was last recorded stay as they were.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_save_over_an_unrecorded_hand_edit_is_recorded_and_announced() {
        use serde_json::json;
        let (state, storage, root) = fixture().await;
        let install = |body| {
            let request = serde_json::from_value(body).unwrap();
            save_security_settings(&state, SettingsScope::Install, request)
        };
        install(json!({"egress_hosts":["mine.test"]}))
            .await
            .unwrap();
        let path = root.path().join("config.toml");
        std::fs::write(&path, "[sandbox]\negress_hosts=['theirs.test']\n").unwrap();
        let waiting = read_security_settings(&state, SettingsScope::Install)
            .await
            .unwrap();
        assert_eq!(waiting.effective.egress_hosts, ["mine.test"]);
        assert_eq!(
            waiting.after_restart.unwrap().checks.egress_hosts,
            ["theirs.test"]
        );
        let mut signals = state.broadcast.subscribe();
        let saved = install(json!({"egress_hosts":["mine.test"]}))
            .await
            .unwrap();
        assert!(saved.after_restart.is_none());
        assert!(matches!(
            signals.try_recv(),
            Ok(swage_protocol::client::websocket::ServerEvent::SettingsChanged)
        ));
        let changes = storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                entity_kind: Some(KIND.into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(changes.len(), 2);
        let change = changes
            .iter()
            .find(|change| change.summary.contains("theirs.test"))
            .expect("the save over the hand edit is on record");
        assert!(change.summary.contains("mine.test"), "{}", change.summary);
        assert_eq!(
            change.metadata["prior_state"]["overrides"]["egress_hosts"],
            json!(["theirs.test"])
        );
        // Saving the same again changes nothing and says nothing.
        install(json!({"egress_hosts":["mine.test"]}))
            .await
            .unwrap();
        assert!(signals.try_recv().is_err());
    }

    /// A hand edit nothing had recorded stays on record when the save that
    /// takes it back also changes something else.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hand_edit_overwritten_beside_another_change_is_on_record() {
        use serde_json::json;
        for scope in ["install", "topic"] {
            let (state, storage, root) = fixture().await;
            let topic = TopicStore::create(
                storage.as_ref(),
                NewTopic {
                    name: "Juniper".into(),
                    slug: "juniper".into(),
                },
            )
            .await
            .unwrap();
            let (scope, path) = match scope {
                "install" => (SettingsScope::Install, root.path().to_path_buf()),
                _ => (
                    SettingsScope::Topic { topic_id: topic.id },
                    topic.location().data_dir(root.path()),
                ),
            };
            let save = |body| {
                let request = serde_json::from_value(body).unwrap();
                save_security_settings(&state, scope.clone(), request)
            };
            save(json!({"egress_hosts":["mine.test"]})).await.unwrap();
            std::fs::write(
                path.join("config.toml"),
                "[sandbox]\negress_hosts=['theirs.test']\n",
            )
            .unwrap();
            save(json!({"egress_hosts":["mine.test"], "sandbox_enabled":false}))
                .await
                .unwrap();
            let summaries = security_summaries(&storage).await;
            assert_eq!(summaries.len(), 2, "{summaries:?}");
            let kept = summaries
                .iter()
                .find(|summary| summary.contains("theirs.test"))
                .unwrap_or_else(|| panic!("the overwritten edit is on record: {summaries:?}"));
            assert!(kept.contains("sandbox relaxed"), "{kept}");
        }
    }

    /// A hand edit that breaks the file just after a save took effect must
    /// not have the save told as refused, which would say nothing changed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_file_broken_just_after_a_save_does_not_make_it_a_refusal() {
        let (state, _storage, root) = fixture().await;
        let path = root.path().join("config.toml");
        for round in 0..20 {
            std::fs::write(&path, "").unwrap();
            let host = format!("round{round}.test");
            let breaking = std::thread::spawn({
                let (path, host) = (path.clone(), host.clone());
                move || {
                    let gives_up = std::time::Instant::now() + std::time::Duration::from_secs(20);
                    while std::time::Instant::now() < gives_up {
                        if std::fs::read_to_string(&path).is_ok_and(|text| text.contains(&host)) {
                            std::fs::write(&path, "[sandbox").unwrap();
                            return;
                        }
                    }
                }
            });
            let request = serde_json::json!({"egress_hosts": [host.clone()]});
            let saved = save_security_settings(
                &state,
                SettingsScope::Install,
                serde_json::from_value(request).unwrap(),
            )
            .await;
            breaking.join().unwrap();
            assert_eq!(
                state.active_config().sandbox.egress_hosts,
                std::slice::from_ref(&host),
                "the save is in force"
            );
            let saved = saved.expect("and is told so");
            assert_eq!(saved.overrides.egress_hosts, Some(vec![host]));
        }
    }

    /// The tools a rule covers can change under a bundle's name by hand,
    /// with the list of rules left as it was.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reading_names_the_tools_asked_about_now_and_after_a_restart() {
        let (state, _storage, root) = fixture().await;
        let path = root.path().join("config.toml");
        let written = |members: &str, timeout: &str| {
            format!(
                "[tools]\nallow = ['*']\nrequire_approval = [{{ tool = 'editing'{timeout} }}]\n\
                 [tools.bundles]\nediting = [{members}]\n"
            )
        };
        std::fs::write(&path, written("'file_edit'", "")).unwrap();
        *state.runtime_config.write().unwrap() =
            swage_config::load_running_config_from(root.path()).unwrap();
        let read = async || {
            let reading = read_security_settings(&state, SettingsScope::Install)
                .await
                .unwrap();
            serde_json::to_value(reading).unwrap()
        };
        let running = read().await;
        assert_eq!(
            running["tools_asked_about"],
            serde_json::json!(["file_edit"])
        );
        assert_eq!(running.get("after_restart"), None);

        std::fs::write(&path, written("'file_edit', 'file_write'", "")).unwrap();
        let waiting = read().await;
        assert_eq!(waiting["tools_asked_about"], running["tools_asked_about"]);
        assert_eq!(
            waiting["after_restart"]["tools_asked_about"],
            serde_json::json!(["file_edit", "file_write"])
        );

        std::fs::write(&path, written("'file_edit'", ", timeout = 30")).unwrap();
        assert_eq!(
            read().await["after_restart"]["tools_asked_about"],
            serde_json::json!([{"tool": "file_edit", "timeout": 30, "timeout_policy": null}])
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn editing_a_timeout_cannot_undo_another_edit_to_the_rule() {
        use serde_json::json;
        let (state, _, root) = fixture().await;
        let save_rules = |body| {
            save_security_settings(
                &state,
                SettingsScope::Install,
                serde_json::from_value(body).unwrap(),
            )
        };
        let rule = json!({"tool":"shell","timeout":12,"timeout_policy":"interrupt"});
        save_rules(json!({"require_approval":[rule]}))
            .await
            .unwrap();
        let path = root.path().join("config.toml");
        let held = std::fs::read_to_string(&path).unwrap();
        let error = save_rules(json!({
            "list_baseline":{"require_approval":[{"tool":"shell","timeout":12}]},
            "require_approval":[{"tool":"shell","timeout":24}]
        }))
        .await
        .unwrap_err();
        assert!(error.message().contains("shell"), "{error}");
        assert_eq!(std::fs::read_to_string(path).unwrap(), held);
        assert_eq!(
            json!(
                state
                    .active_config()
                    .runtime
                    .tools
                    .permissions
                    .require_approval
            ),
            json!([rule])
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn security_lists_keep_concurrent_additions_and_removals() {
        let (state, storage, _root) = fixture().await;
        let topic = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "Notes".into(),
                slug: "notes".into(),
            },
        )
        .await
        .unwrap();
        for scope in [
            SettingsScope::Install,
            SettingsScope::Topic { topic_id: topic.id },
        ] {
            let original = serde_json::json!({"require_approval":["shell","removed"],"local_sockets":["/a"],"egress_hosts":["a.test"]});
            let current = serde_json::json!({"require_approval":["shell","file_write"],"local_sockets":["/a","/b"],"egress_hosts":["b.test"]});
            save_security_settings(
                &state,
                scope.clone(),
                serde_json::from_value(current).unwrap(),
            )
            .await
            .unwrap();
            let edit = serde_json::json!({"list_baseline":original,"require_approval":[{"tool":"shell","timeout":27},"removed"],"local_sockets":["/c"],"egress_hosts":["a.test","c.test"]});
            let saved = save_security_settings(
                &state,
                scope.clone(),
                serde_json::from_value(edit).unwrap(),
            )
            .await
            .unwrap();
            let rules = &saved.effective.require_approval;
            assert_eq!(rules.len(), 2);
            assert_eq!(rules[1].tool_name(), "file_write");
            assert_eq!(serde_json::to_value(&rules[0]).unwrap()["timeout"], 27);
            assert_eq!(saved.effective.local_sockets, ["/b", "/c"]);
            assert_eq!(saved.effective.egress_hosts, ["b.test", "c.test"]);
            let reset = serde_json::json!({"list_baseline":original,"require_approval":null});
            assert!(
                save_security_settings(&state, scope, serde_json::from_value(reset).unwrap())
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_file_the_loader_refuses_is_neither_saved_over_nor_trimmed() {
        let (state, _, root) = fixture().await;
        let path = root.path().join("config.toml");
        let body = "[misspelt_section]\nmember = 1\n";
        std::fs::write(&path, body).unwrap();
        let error = save_security_settings(
            &state,
            SettingsScope::Install,
            serde_json::from_value(serde_json::json!({"require_approval": []})).unwrap(),
        )
        .await
        .expect_err("the loader refuses the unknown section, so the save does too");
        assert!(
            error.message().contains("misspelt_section"),
            "{}",
            error.message()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn absent_overrides_preserve_stored_security() {
        let (state, _, _root) = fixture().await;
        save_security_settings(
            &state,
            SettingsScope::Install,
            save(SecurityOverrides {
                permission_preset: None,
                waits_for_yes: None,
                sandbox_enabled: Some(false),
                sandbox_network: None,
                access_gate: Some(AccessGateMode::Warn),
                require_approval: Some(vec![
                    RequireApprovalEntry::Simple("shell".into()),
                    RequireApprovalEntry::Simple("file_write".into()),
                ]),
                ..Default::default()
            }),
        )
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
            serde_json::json!(["shell", "file_write"]),
            "sandbox-only save changed the approval list"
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
                permission_preset: None,
                waits_for_yes: None,
                sandbox_enabled: Some(false),
                sandbox_network: None,
                require_approval: Some(
                    serde_json::from_value(serde_json::json!(["shell"])).unwrap(),
                ),
                access_gate: Some(AccessGateMode::Warn),
                ..Default::default()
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
        assert_eq!(
            reset.overrides.require_approval.unwrap()[0].tool_name(),
            "shell"
        );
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
    async fn concurrent_general_and_security_saves_preserve_both_fields() {
        let (state, _, root) = fixture().await;
        let mut general = general_save_from_reading(&state).await;
        general["tools"]["max_output_bytes"] = serde_json::json!(123_456);
        let request = serde_json::from_value(general).expect("build a writable settings request");
        let path = root.path().join("config.toml");
        let (waiting, resume) = crate::settings::config_write_pause::before_write(path.clone());
        let general_state = state.clone();
        let general_save = tokio::spawn(async move {
            crate::settings::save_settings(&general_state, request)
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
        let partial = read_partial(&path, &swage_config::HierarchyLevel::Global)
            .await
            .unwrap();
        assert_eq!(
            partial.runtime.tools.as_ref().unwrap().max_output_bytes,
            Some(123_456),
            "successful general save was lost by the concurrent security save"
        );
        assert_eq!(
            overrides_from_partial(&partial).sandbox_enabled,
            Some(false),
            "successful security save was lost by the concurrent general save"
        );
    }

    /// Copy the writable fields of the settings reading into a general save.
    async fn general_save_from_reading(state: &AppState) -> serde_json::Value {
        let mut general =
            serde_json::to_value(crate::settings::load_settings(state).await.unwrap()).unwrap();
        let fields = general.as_object_mut().unwrap();
        for field in [
            "sandbox",
            "model_effort_choices",
            "listed_model_counts",
            "restart_required",
            "can_restart",
            "agent_set_addresses",
            "provider_problems",
            "revision",
        ] {
            fields.remove(field);
        }
        fields["tools"]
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
        with_approvals["tools"]["require_approval"] = serde_json::json!([]);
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
            .runtime
            .tools
            .permissions
            .bundles
            .insert("risky".into(), shipped);
        config.runtime.tools.permissions.require_approval =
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
    async fn an_approval_entry_covers_the_tool_whose_name_a_bundle_shares() {
        let (state, _, _root) = fixture().await;
        let mut config = state.active_config();
        config
            .runtime
            .tools
            .permissions
            .bundles
            .insert("file_read".into(), vec!["web_fetch".into()]);
        config.runtime.tools.permissions.require_approval =
            vec![swage_config::model::RequireApprovalEntry::Simple(
                "file_read".into(),
            )];
        state.replace_runtime(
            config,
            state.active_provider(),
            crate::tool::ToolDispatcher::allow_all(vec![Arc::new(
                crate::tool::file_read::FileReadTool {
                    max_output_bytes: 4096,
                },
            )
                as Arc<dyn crate::tool::Tool>]),
        );
        let reading = ResolvedScope::resolve(&state, &SettingsScope::Install)
            .await
            .unwrap()
            .reading(&state)
            .await
            .unwrap();
        assert_eq!(reading.gated_tools, ["file_read", "web_fetch"]);
    }

    #[tokio::test]
    async fn security_reading_lists_the_active_registry_for_the_picker() {
        let (state, _, _root) = fixture().await;
        let mut config = state.active_config();
        config
            .runtime
            .tools
            .permissions
            .bundles
            .insert("review".into(), vec!["file_read".into()]);
        state.replace_runtime(
            config,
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
        assert!(
            reading
                .available_tools
                .iter()
                .any(|name| name == "file_read")
        );
        assert!(reading.available_tools.iter().any(|name| name == "review"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approval_picker_keeps_the_separate_workflow_permissions() {
        use crate::tool::{workflow_run::WorkflowRunTool, workflows};
        use swage_protocol::client::settings_choices::SettingsCatalogue;

        let (state, _, _root) = fixture_with_tools(vec![
            Arc::new(WorkflowRunTool),
            Arc::new(workflows::SCRIPTS),
            Arc::new(workflows::INSPECT),
            Arc::new(workflows::CONTROL),
        ])
        .await;
        let choices = crate::settings::choices::read(&state).await.unwrap();
        assert!(!choices.offers(SettingsCatalogue::Tool, "workflow_save"));
        assert!(choices.offers(SettingsCatalogue::Tool, "workflow_scripts"));
        let tools = choices
            .catalogues
            .into_iter()
            .find(|entry| entry.catalogue == SettingsCatalogue::Tool)
            .unwrap()
            .choices
            .into_iter()
            .chain(choices.tool_grants)
            .map(|choice| choice.value)
            .collect::<Vec<_>>();
        let security = read_security_settings(&state, SettingsScope::Install)
            .await
            .unwrap();
        for name in [
            "workflow_run",
            "workflow_scripts",
            "workflow_inspect",
            "workflow_control",
            "workflow_list",
            "workflow_save",
            "workflow_run_status",
            "workflow_run_account",
            "workflow_hold",
            "run_event_post",
            "workflow",
            "workflow_question",
        ] {
            for offered in [&tools, &security.available_tools] {
                assert_eq!(
                    offered
                        .iter()
                        .filter(|value| value.as_str() == name)
                        .count(),
                    1,
                    "{name}"
                );
            }
        }

        for (choice, lists) in [("workflow_save", false), ("workflow_scripts", true)] {
            let saved = save_security_settings(
                &state,
                SettingsScope::Install,
                save(SecurityOverrides {
                    require_approval: Some(vec![RequireApprovalEntry::Simple(choice.into())]),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
            let asked = tool_names(&saved.tools_asked_about.unwrap());
            assert!(
                asked.iter().any(|name| name == "workflow_save"),
                "{asked:?}"
            );
            assert_eq!(
                asked.iter().any(|name| name == "workflow_list"),
                lists,
                "{asked:?}"
            );
        }
    }

    fn save(overrides: SecurityOverrides) -> SaveSecuritySettingsRequest {
        serde_json::from_value(serde_json::to_value(overrides).unwrap()).unwrap()
    }

    fn no_overrides(overrides: &SecurityOverrides) -> bool {
        overrides.sandbox_enabled.is_none()
            && overrides.sandbox_network.is_none()
            && overrides.require_approval.is_none()
            && overrides.access_gate.is_none()
            && overrides.permission_preset.is_none()
            && overrides.waits_for_yes.is_none()
            && overrides.local_sockets.is_none()
            && overrides.egress_hosts.is_none()
            && overrides.browser_hosts.is_none()
    }

    /// A socket allowed to sandboxed commands is a check relaxed, by the
    /// scope whose own list allows it, so that no page says every shipped
    /// check is in force while one is; and so is a variable of the
    /// gateway's environment handed to every command.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_allowed_socket_and_a_passed_variable_are_relaxed_checks() {
        let (state, storage, _root) = fixture().await;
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
        let request = |body| serde_json::from_value::<SaveSecuritySettingsRequest>(body).unwrap();
        let relaxes = |reading: &SecuritySettingsResponse, check| {
            reading
                .relaxed
                .iter()
                .find(|entry| entry.check == check)
                .cloned()
        };

        let untouched = read_security_settings(&state, SettingsScope::Install)
            .await
            .expect("read");
        assert!(untouched.relaxed.is_empty(), "{:?}", untouched.relaxed);

        let in_topic = save_security_settings(
            &state,
            scope.clone(),
            request(serde_json::json!({ "local_sockets": ["/run/docker.sock"] })),
        )
        .await
        .expect("topic save");
        let relaxed = relaxes(&in_topic, SecurityCheck::LocalSockets).expect("relaxed");
        assert_eq!(relaxed.relaxed_by, scope);
        assert!(relaxed.detail.contains("/run/docker.sock"), "{relaxed:?}");
        // The install has relaxed nothing itself.
        let install = read_security_settings(&state, SettingsScope::Install)
            .await
            .expect("read");
        assert!(relaxes(&install, SecurityCheck::LocalSockets).is_none());

        // With the sandbox off nothing is kept from a command, and that is
        // the relaxation told.
        let unsandboxed = save_security_settings(
            &state,
            scope,
            request(serde_json::json!({ "sandbox_enabled": false })),
        )
        .await
        .expect("topic save");
        assert!(relaxes(&unsandboxed, SecurityCheck::LocalSockets).is_none());
        assert!(relaxes(&unsandboxed, SecurityCheck::Sandbox).is_some());

        state
            .runtime_config
            .write()
            .unwrap()
            .sandbox
            .environment_passthrough = vec!["GH_TOKEN".into()];
        let install = read_security_settings(&state, SettingsScope::Install)
            .await
            .expect("read");
        let relaxed = relaxes(&install, SecurityCheck::CommandEnvironment).expect("relaxed");
        assert_eq!(relaxed.relaxed_by, SettingsScope::Install);
        assert!(relaxed.detail.contains("GH_TOKEN"), "{relaxed:?}");
    }

    /// The lists of what a command may reach are saved, applied and recorded
    /// as the checks are, and a topic's own list stands in place of the
    /// install's.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_saved_socket_or_host_list_applies_at_once_and_is_recorded_by_what_moved() {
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
        let request = |body| serde_json::from_value::<SaveSecuritySettingsRequest>(body).unwrap();
        let saved = save_security_settings(
            &state,
            SettingsScope::Install,
            request(serde_json::json!({
                "local_sockets": ["/run/docker.sock", "~/.docker/run"],
                "egress_hosts": ["*.crates.io"]
            })),
        )
        .await
        .expect("install save");
        assert_eq!(
            saved.effective.local_sockets,
            ["/run/docker.sock", "~/.docker/run"]
        );
        let active = state.active_config().sandbox;
        assert_eq!(active.local_sockets, saved.effective.local_sockets);
        assert_eq!(active.egress_hosts, ["*.crates.io"]);

        let scope = SettingsScope::Topic { topic_id: topic.id };
        let narrowed = save_security_settings(
            &state,
            scope.clone(),
            request(serde_json::json!({ "local_sockets": [] })),
        )
        .await
        .expect("topic save");
        assert!(narrowed.effective.local_sockets.is_empty());
        assert_eq!(narrowed.effective.egress_hosts, ["*.crates.io"]);
        let cleared = save_security_settings(
            &state,
            scope,
            request(serde_json::json!({ "local_sockets": null })),
        )
        .await
        .expect("topic clears its list");
        assert_eq!(cleared.effective.local_sockets.len(), 2);

        save_security_settings(
            &state,
            SettingsScope::Install,
            request(serde_json::json!({ "local_sockets": null, "egress_hosts": null })),
        )
        .await
        .expect("install clears both");
        let written = std::fs::read_to_string(root.path().join("config.toml")).unwrap();
        assert!(!written.contains("sandbox"), "{written}");

        assert_eq!(
            security_summaries(&storage).await,
            [
                "security settings saved for the install: local sockets added /run/docker.sock and ~/.docker/run, hosts reached without asking added *.crates.io",
                "security settings saved for topic Orchard: local sockets removed /run/docker.sock and ~/.docker/run",
                "security settings saved for topic Orchard: local sockets added /run/docker.sock and ~/.docker/run",
                "security settings saved for the install: local sockets removed /run/docker.sock and ~/.docker/run, hosts reached without asking removed *.crates.io",
            ]
        );
    }

    #[tokio::test]
    async fn an_entry_that_could_name_no_socket_or_host_is_refused() {
        let (state, _, root) = fixture().await;
        for body in [
            serde_json::json!({ "local_sockets": ["docker.sock"] }),
            serde_json::json!({ "local_sockets": [""] }),
            serde_json::json!({ "egress_hosts": ["https://github.com"] }),
            serde_json::json!({ "egress_hosts": ["github.com:443"] }),
            serde_json::json!({ "egress_hosts": ["*"] }),
            serde_json::json!({ "egress_hosts": ["*."] }),
        ] {
            save_security_settings(
                &state,
                SettingsScope::Install,
                serde_json::from_value(body.clone()).unwrap(),
            )
            .await
            .expect_err(&body.to_string());
        }
        assert!(!root.path().join("config.toml").exists());
        for host in ["github.com", "*.github.com", "10.0.0.7", "::1"] {
            check_egress_host(host).expect(host);
        }
    }

    /// Set in the file and read at start, a variable passed to commands is
    /// recorded as the gateway starts with it, and a record that says
    /// nothing of the lists still reads.
    #[tokio::test(flavor = "multi_thread")]
    async fn passed_variables_are_recorded_beside_a_record_without_the_lists() {
        let (state, storage, _root) = fixture().await;
        save_security_settings(
            &state,
            SettingsScope::Install,
            save(SecurityOverrides {
                sandbox_enabled: Some(false),
                ..Default::default()
            }),
        )
        .await
        .expect("install save");
        let mut recorded = storage
            .list_audit_events()
            .await
            .unwrap()
            .pop()
            .expect("the save's record")
            .metadata["new_state"]
            .clone();
        let effective = recorded["effective"].as_object_mut().unwrap();
        for list in [
            "local_sockets",
            "egress_hosts",
            "environment_passthrough",
            "waits_for_yes",
        ] {
            effective.remove(list).expect("a list of its own");
        }
        // The start then meets the record as release 0.1.0 wrote it.
        let earlier = read_record(recorded.clone()).expect("still reads");
        storage
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE audit_events
                     SET metadata_json = json_set(metadata_json, '$.new_state', json(?1))",
                    [recorded.to_string()],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        assert!(earlier.response.effective.local_sockets.is_empty());
        assert_eq!(
            earlier.response.effective.waits_for_yes,
            WaitsForYes::shipped()
        );

        state
            .runtime_config
            .write()
            .unwrap()
            .sandbox
            .environment_passthrough = vec!["GH_TOKEN".into()];
        for _ in 0..2 {
            record_install_settings_in_force(&state)
                .await
                .expect("audit at startup");
        }
        assert_eq!(
            security_summaries(&storage).await,
            [
                "security settings saved for the install: sandbox relaxed",
                "security settings found in the configuration file for the install: variables passed to commands added GH_TOKEN",
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_changed_sandbox_network_is_recorded_by_what_it_was_and_is() {
        let (state, storage, _root) = fixture().await;
        for network in [
            swage_config::SandboxNetwork::None,
            swage_config::SandboxNetwork::Open,
        ] {
            save_security_settings(
                &state,
                SettingsScope::Install,
                save(SecurityOverrides {
                    sandbox_network: Some(network),
                    ..Default::default()
                }),
            )
            .await
            .expect("save");
        }
        assert_eq!(
            security_summaries(&storage).await,
            [
                "security settings saved for the install: sandbox network changed from open to none",
                "security settings saved for the install: sandbox network changed from none to open",
            ]
        );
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
        assert_eq!(
            state.active_config().revision,
            1,
            "the settings the relaxation changed are numbered later"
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
            serde_json::json!({"sandbox_enabled": false, "permission_preset": "unrestricted"}),
            serde_json::json!({"sandbox_enabled": true}),
            serde_json::json!({"sandbox_enabled": true, "permission_preset": null}),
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
                "security settings saved for the install: sandbox relaxed, session preset relaxed",
                "security settings saved for the install: sandbox restored",
                "security settings saved for the install: session preset restored",
            ]
        );
    }

    /// The approval prompts move by the tools a turn would ask about: a tool
    /// beyond the shipped list counts, and a bundle in place of its tools
    /// moves nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_approval_prompts_move_by_the_tools_asked_about() {
        let (state, storage, root) = fixture().await;
        std::fs::write(
            root.path().join("config.toml"),
            "[tools.bundles]\nediting=['file_edit','file_write']",
        )
        .unwrap();
        let mut config = state.active_config();
        config.runtime.tools.permissions.bundles.insert(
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
    async fn a_thing_moved_on_or_off_what_waits_for_a_yes_applies_at_once_and_is_named() {
        let (state, storage, _root) = fixture().await;
        for list in [
            serde_json::json!(["administrator", "private"]),
            serde_json::json!(["administrator", "private", "unconfined"]),
        ] {
            save_security_settings(
                &state,
                SettingsScope::Install,
                serde_json::from_value(serde_json::json!({"waits_for_yes": list})).unwrap(),
            )
            .await
            .expect("save");
            let applied = serde_json::to_value(state.active_config().waits_for_yes).unwrap();
            assert_eq!(applied, list);
        }
        let mut summaries = security_summaries(&storage).await;
        summaries.sort();
        assert_eq!(
            summaries,
            [
                "security settings saved for the install: unconfined no longer waits for a yes",
                "security settings saved for the install: unconfined now waits for a yes",
            ]
        );
    }

    /// An entry written into the file by hand counts from when Swage reads it,
    /// and a save of something else can be the first to.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_thing_listed_by_hand_ends_earlier_yeses_whichever_setting_is_saved_next() {
        use swage_protocol::client::question::{QuestionSubject, RememberedAnswer, RememberedFor};

        let (state, storage, root) = fixture().await;
        let orchard = NewTopic {
            name: "Orchard".into(),
            slug: "orchard".into(),
        };
        let topic = TopicStore::create(storage.as_ref(), orchard).await.unwrap();
        let scope = SettingsScope::Topic { topic_id: topic.id };
        let saves = async |change: serde_json::Value| {
            let change = serde_json::from_value(change).unwrap();
            (save_security_settings(&state, scope.clone(), change).await).expect("save");
        };
        saves(serde_json::json!({"sandbox_enabled": true})).await;
        let answer = RememberedAnswer {
            subject: QuestionSubject::Site {
                host: "bank.example.org".into(),
            },
            remembered_for: RememberedFor::Topic { topic_id: topic.id },
            leaves_out: Vec::new(),
        };
        storage.remember_answer(answer, None).await.unwrap();

        let file = topic.location().data_dir(root.path()).join("config.toml");
        let written = std::fs::read_to_string(&file).unwrap();
        std::fs::write(
            &file,
            format!("waits_for_yes = ['private', 'site:bank.example.org']\n{written}"),
        )
        .unwrap();
        saves(serde_json::json!({"egress_hosts": ["news.example.org"]})).await;

        let left = storage.every_remembered_answer().await.unwrap();
        assert!(left.is_empty(), "{left:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_relaxation_is_recorded_when_it_is_made_and_not_on_later_saves() {
        let (state, storage, _root) = fixture().await;
        // Each save supplies only the fields it names; the rest stand.
        for body in [
            serde_json::json!({"sandbox_enabled": false}),
            serde_json::json!({"sandbox_enabled": false}),
            serde_json::json!({}),
            // Pinning the running default changes the file once.
            serde_json::json!({"access_gate": "token"}),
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

    /// A save puts into force the checks it names and no others: what was
    /// written into the install's file by hand, and is not yet loaded,
    /// stays in the file and out of force until a restart loads it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_save_leaves_a_check_written_by_hand_out_of_force() {
        use swage_protocol::client::settings::SandboxNetwork;
        let (state, _storage, root) = fixture().await;
        let path = root.path().join("config.toml");
        let held = std::fs::read_to_string(&path).unwrap_or_default();
        std::fs::write(&path, format!("{held}\n[sandbox]\nnetwork = \"none\"\n"))
            .expect("write the install file by hand");
        assert_eq!(state.active_config().sandbox.network, SandboxNetwork::Open);

        save_security_settings(
            &state,
            SettingsScope::Install,
            serde_json::from_value(serde_json::json!({"require_approval": ["shell"]})).unwrap(),
        )
        .await
        .expect("save");
        let running = state.active_config();
        assert_eq!(
            running.runtime.tools.permissions.require_approval.len(),
            1,
            "the check the save names is in force"
        );
        assert_eq!(
            running.sandbox.network,
            SandboxNetwork::Open,
            "the hand-written line is not in force"
        );
        let reloaded = swage_config::load_resolved_config_from(
            root.path(),
            &ScopeLocation::General,
            "default",
        )
        .expect("the saved file reloads");
        assert_eq!(
            reloaded.sandbox.network,
            SandboxNetwork::None,
            "and the file still holds it"
        );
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
        record_relaxations_set_in_files(&state, Some(topic.id), AGENT)
            .await
            .expect("reconcile");
        assert!(security_summaries(&storage).await.is_empty());

        let topic_config = topic.location().data_dir(root.path()).join("config.toml");
        std::fs::create_dir_all(topic_config.parent().unwrap()).unwrap();
        std::fs::write(&topic_config, "[sandbox]\nenabled = false\n").unwrap();
        for _ in 0..2 {
            record_relaxations_set_in_files(&state, Some(topic.id), AGENT)
                .await
                .expect("reconcile");
        }
        std::fs::write(&topic_config, "").unwrap();
        record_relaxations_set_in_files(&state, Some(topic.id), AGENT)
            .await
            .expect("reconcile");

        save_security_settings(
            &state,
            SettingsScope::Install,
            serde_json::from_value(serde_json::json!({"sandbox_enabled": false})).unwrap(),
        )
        .await
        .expect("install save");
        record_relaxations_set_in_files(&state, Some(topic.id), AGENT)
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
            record_relaxations_set_in_files(&state, Some(topic.id), AGENT)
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
            record_relaxations_set_in_files(&state, Some(topic.id), AGENT)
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

    /// Skipping questions bypasses every approval the list asks for, so the
    /// install's record says the prompts were relaxed even where the list
    /// itself is unchanged.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_bypass_of_the_approval_prompts_is_recorded_as_a_relaxation() {
        let (state, storage, _root) = fixture().await;
        let mut config = state.active_config();
        config.runtime.tools.permissions.require_approval =
            vec![swage_config::RequireApprovalEntry::Simple("shell".into())];
        *state.runtime_config.write().unwrap() = config.clone();
        record_relaxations_set_in_files(&state, None, AGENT)
            .await
            .expect("record");
        config.dangerously_skip_permissions = true;
        *state.runtime_config.write().unwrap() = config;
        record_relaxations_set_in_files(&state, None, AGENT)
            .await
            .expect("record");
        let summaries = security_summaries(&storage).await;
        assert_eq!(
            summaries,
            [
                "security settings found in the configuration file for the install: \
                 approval prompts tightened",
                "security settings found in the configuration file for the install: \
                 approval prompts relaxed",
            ]
        );

        // With nothing on the list, the bypass alone still moves the check.
        let (state, storage, _root) = fixture().await;
        record_relaxations_set_in_files(&state, None, AGENT)
            .await
            .expect("record");
        state
            .runtime_config
            .write()
            .unwrap()
            .dangerously_skip_permissions = true;
        record_relaxations_set_in_files(&state, None, AGENT)
            .await
            .expect("record");
        assert_eq!(
            security_summaries(&storage)
                .await
                .last()
                .map(String::as_str),
            Some(
                "security settings found in the configuration file for the install: \
                 approval prompts relaxed"
            )
        );
    }

    /// The gateway keeps the bypass it started with until it stops, and the
    /// file decides what the next start does.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_question_bypass_taken_out_of_the_file_ends_at_the_restart() {
        let (mut state, _storage, root) = fixture().await;
        let mut started = state.active_config();
        started.dangerously_skip_permissions = true;
        *state.runtime_config.write().unwrap() = started.clone();
        state.config = started;
        let path = root.path().join("config.toml");
        std::fs::write(&path, "dangerously_skip_permissions = true").unwrap();
        let reading = read_security_settings(&state, SettingsScope::Install)
            .await
            .unwrap();
        assert!(reading.effective.questions_skipped);
        assert_eq!(reading.after_restart, None);
        std::fs::write(&path, "").unwrap();
        let reading = read_security_settings(&state, SettingsScope::Install)
            .await
            .unwrap();
        assert!(reading.effective.questions_skipped);
        assert!(!reading.after_restart.unwrap().checks.questions_skipped);
    }

    /// With Ask before changes on, removing `dangerously_skip_permissions`
    /// from `config.toml` does not change which `require_approval` tools
    /// (including read-only tools like `file_read`) ask. With Ask before
    /// changes off, those tools are skipped now and will ask after restart.
    #[tokio::test(flavor = "multi_thread")]
    async fn removing_question_bypass_keeps_read_tool_approvals_unchanged_under_ask_before_changes()
    {
        let (mut state, _storage, root) = fixture().await;
        let path = root.path().join("config.toml");

        // 1. Ask before changes on: file_read already asks now and after restart.
        let mut started = state.active_config();
        started.dangerously_skip_permissions = true;
        started.ask_before_changes = true;
        started.runtime.tools.permissions.require_approval =
            vec![swage_config::RequireApprovalEntry::Simple(
                "file_read".into(),
            )];
        *state.runtime_config.write().unwrap() = started.clone();
        state.config = started;
        std::fs::write(
            &path,
            "ask_before_changes = true\n\n[tools]\nrequire_approval = [\"file_read\"]\n",
        )
        .unwrap();

        let reading = read_security_settings(&state, SettingsScope::Install)
            .await
            .unwrap();
        let now_tools = tool_names(reading.tools_asked_about.as_deref().unwrap_or(&[]));
        let after = reading
            .after_restart
            .as_ref()
            .expect("removing dangerously_skip_permissions waits for restart");
        let after_tools = tool_names(&after.tools_asked_about);
        assert!(
            now_tools.iter().any(|name| name == "file_read"),
            "file_read already asks while ask_before_changes overrides dangerously_skip_permissions: {now_tools:?}"
        );
        assert_eq!(
            now_tools, after_tools,
            "removing dangerously_skip_permissions does not change which tools ask when ask_before_changes is on"
        );

        // 2. Ask before changes on, adding bypass: file_read still asks now and after restart.
        let mut started_no_bypass = state.active_config();
        started_no_bypass.dangerously_skip_permissions = false;
        started_no_bypass.ask_before_changes = true;
        *state.runtime_config.write().unwrap() = started_no_bypass.clone();
        state.config = started_no_bypass;
        std::fs::write(
            &path,
            "dangerously_skip_permissions = true\nask_before_changes = true\n\n[tools]\nrequire_approval = [\"file_read\"]\n",
        )
        .unwrap();

        let reading = read_security_settings(&state, SettingsScope::Install)
            .await
            .unwrap();
        let now_tools = tool_names(reading.tools_asked_about.as_deref().unwrap_or(&[]));
        let after = reading
            .after_restart
            .as_ref()
            .expect("adding dangerously_skip_permissions waits for restart");
        let after_tools = tool_names(&after.tools_asked_about);
        assert!(
            now_tools.iter().any(|name| name == "file_read"),
            "file_read asks before restart: {now_tools:?}"
        );
        assert_eq!(
            now_tools, after_tools,
            "adding dangerously_skip_permissions does not change which tools ask when ask_before_changes is on"
        );

        // 3. Ask before changes off, removing bypass: file_read is skipped now and asks after restart.
        let mut without_ask = state.active_config();
        without_ask.dangerously_skip_permissions = true;
        without_ask.ask_before_changes = false;
        *state.runtime_config.write().unwrap() = without_ask.clone();
        state.config = without_ask;
        std::fs::write(&path, "[tools]\nrequire_approval = [\"file_read\"]\n").unwrap();

        let reading = read_security_settings(&state, SettingsScope::Install)
            .await
            .unwrap();
        let now_tools = tool_names(reading.tools_asked_about.as_deref().unwrap_or(&[]));
        let after = reading.after_restart.as_ref().unwrap();
        let after_tools = tool_names(&after.tools_asked_about);
        assert!(
            now_tools.is_empty(),
            "without ask_before_changes, dangerously_skip_permissions skips file_read: {now_tools:?}"
        );
        assert!(
            after_tools.iter().any(|name| name == "file_read"),
            "after restart without dangerously_skip_permissions, file_read will ask: {after_tools:?}"
        );

        // 4. Ask before changes off, adding bypass: file_read asks now and is skipped after restart.
        let mut without_ask_no_bypass = state.active_config();
        without_ask_no_bypass.dangerously_skip_permissions = false;
        without_ask_no_bypass.ask_before_changes = false;
        *state.runtime_config.write().unwrap() = without_ask_no_bypass.clone();
        state.config = without_ask_no_bypass;
        std::fs::write(
            &path,
            "dangerously_skip_permissions = true\n\n[tools]\nrequire_approval = [\"file_read\"]\n",
        )
        .unwrap();

        let reading = read_security_settings(&state, SettingsScope::Install)
            .await
            .unwrap();
        let now_tools = tool_names(reading.tools_asked_about.as_deref().unwrap_or(&[]));
        let after = reading.after_restart.as_ref().unwrap();
        let after_tools = tool_names(&after.tools_asked_about);
        assert!(
            now_tools.iter().any(|name| name == "file_read"),
            "before restart without dangerously_skip_permissions, file_read asks: {now_tools:?}"
        );
        assert!(
            after_tools.is_empty(),
            "after restart with dangerously_skip_permissions and ask_before_changes=false, file_read is skipped: {after_tools:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_topic_question_bypass_is_attributed_and_recorded_once() {
        let (state, storage, root) = fixture().await;
        let topic = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "Juniper".into(),
                slug: "juniper".into(),
            },
        )
        .await
        .unwrap();
        let scope = SettingsScope::Topic { topic_id: topic.id };
        let directory = topic.location().data_dir(root.path());
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("config.toml");
        std::fs::write(&path, "dangerously_skip_permissions = true").unwrap();
        for _ in 0..2 {
            record_relaxations_set_in_files(&state, Some(topic.id), AGENT)
                .await
                .unwrap();
        }
        let reading = read_security_settings(&state, scope.clone()).await.unwrap();
        assert!(reading.effective.questions_skipped);
        assert!(reading.relaxed.iter().any(|check| {
            check.check == SecurityCheck::ApprovalPrompts && check.relaxed_by == scope
        }));
        assert_eq!(
            security_summaries(&storage).await,
            [
                "security settings found in the configuration file for topic Juniper: approval prompts relaxed"
            ]
        );
        std::fs::write(&path, "").unwrap();
        record_relaxations_set_in_files(&state, Some(topic.id), AGENT)
            .await
            .unwrap();
        assert_eq!(
            security_summaries(&storage)
                .await
                .last()
                .map(String::as_str),
            Some(
                "security settings found in the configuration file for topic Juniper: approval prompts restored"
            )
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn security_save_names_a_hand_edit_and_a_starting_preset_change() {
        let (state, storage, root) = fixture().await;
        let topic = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "Juniper".into(),
                slug: "juniper".into(),
            },
        )
        .await
        .unwrap();
        let scope = SettingsScope::Topic { topic_id: topic.id };
        let req = |preset| SaveSecuritySettingsRequest {
            permission_preset: Some(Some(preset)),
            ..Default::default()
        };
        save_security_settings(
            &state,
            scope.clone(),
            req(PermissionPreset::TakesWhatItNeeds),
        )
        .await
        .unwrap();
        let path = topic.location().data_dir(root.path()).join("config.toml");
        let before = std::fs::read_to_string(&path).unwrap();
        std::fs::write(
            path,
            format!("dangerously_skip_permissions = true\n{before}"),
        )
        .unwrap();

        save_security_settings(&state, scope, req(PermissionPreset::Workspace))
            .await
            .unwrap();

        let events = storage.list_audit_events().await.unwrap();
        let event = events
            .iter()
            .find(|event| {
                event.metadata["new_state"]["effective"]["permission_preset"] == "workspace"
            })
            .unwrap();
        assert!(
            event.summary.contains("session preset restored"),
            "{events:#?}"
        );
        assert_eq!(
            event.metadata["prior_state"]["effective"]["questions_skipped"],
            false
        );
        assert_eq!(
            event.metadata["new_state"]["effective"]["questions_skipped"],
            true
        );
        let changes = event.metadata["changes"].as_array().unwrap();
        assert_eq!(changes.len(), 2);
        assert!(
            changes
                .iter()
                .any(|change| change["label"] == "Questions" && change["new"] == true)
        );
        assert!(
            changes
                .iter()
                .any(|change| change["label"] == "How agents run in new sessions"
                    && change["prior"] == "takes_what_it_needs"
                    && change["new"] == "workspace")
        );
    }

    /// A topic that is given a preset goes on asking as the install does
    /// unless the save says otherwise.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_topic_given_a_preset_goes_on_asking_as_the_install_does() {
        let (state, storage, root) = fixture().await;
        let topic = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "Juniper".into(),
                slug: "juniper".into(),
            },
        )
        .await
        .unwrap();
        let scope = SettingsScope::Topic { topic_id: topic.id };
        let save = async |scope: &SettingsScope, request: serde_json::Value| {
            let request = serde_json::from_value(request).unwrap();
            save_security_settings(&state, scope.clone(), request)
                .await
                .unwrap()
                .effective
                .ask_before_changes
        };
        assert!(
            save(
                &SettingsScope::Install,
                serde_json::json!({"ask_before_changes": true})
            )
            .await
        );
        let workspace = serde_json::json!({"permission_preset": "workspace"});
        assert!(save(&scope, workspace.clone()).await);
        let file = topic.location().data_dir(root.path()).join("config.toml");
        let written = std::fs::read_to_string(file).unwrap();
        assert!(written.contains("ask_before_changes = true"), "{written}");

        assert!(!save(&scope, serde_json::json!({"ask_before_changes": false})).await);
        assert!(!save(&scope, workspace).await, "it says so itself");
        assert!(save(&scope, serde_json::json!({"ask_before_changes": null})).await);
        let summaries: Vec<_> = storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .map(|event| event.summary)
            .collect();
        for turned in ["on", "off"] {
            let expected = format!("for topic Juniper: asking before changes turned {turned}");
            assert!(
                summaries.iter().any(|summary| summary.ends_with(&expected)),
                "{summaries:?}"
            );
        }
    }

    /// The last record 0.2.0 made of an install that read without acting is
    /// that install as it reads now, so nothing is recorded again.
    #[test]
    fn a_record_of_the_read_only_preset_reads_as_asking_before_changes() {
        let mut recorded = serde_json::json!({
            "scope": {"kind": "install"},
            "effective": shipped_defaults(),
            "overrides": {"permission_preset": "read_only"},
            "relaxed": [],
            "available_tools": [],
            "approval_bundles": {},
            "skip_questions": null,
        });
        let effective = recorded["effective"].as_object_mut().unwrap();
        effective.remove("ask_before_changes");
        let unasking = read_record(recorded.clone()).unwrap().response;
        assert!(!unasking.effective.ask_before_changes);
        assert_eq!(unasking.overrides.ask_before_changes, Some(true));

        recorded["effective"]["permission_preset"] = "read_only".into();
        let read = read_record(recorded).unwrap().response.effective;
        assert_eq!(read.permission_preset, PermissionPreset::Workspace);
        assert!(read.ask_before_changes);
    }

    /// Turning the sandbox off relaxes the sandbox alone: it records no
    /// movement of the approval prompts, and an approval entry saved without
    /// the sandbox moves the prompts as it would with it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_relaxed_sandbox_moves_no_approval_prompt() {
        let (state, storage, _root) =
            fixture_with_tools(vec![Arc::new(crate::tool::file_write::FileWriteTool)]).await;
        let overrides = |require_approval: Vec<RequireApprovalEntry>| SecurityOverrides {
            permission_preset: None,
            waits_for_yes: None,
            sandbox_enabled: Some(false),
            sandbox_network: None,
            access_gate: None,
            require_approval: Some(require_approval),
            ..Default::default()
        };
        save_security_settings(&state, SettingsScope::Install, save(overrides(vec![])))
            .await
            .unwrap();
        assert_eq!(
            security_summaries(&storage).await,
            ["security settings saved for the install: sandbox relaxed"]
        );
        save_security_settings(
            &state,
            SettingsScope::Install,
            save(overrides(vec![RequireApprovalEntry::Simple(
                "file_write".into(),
            )])),
        )
        .await
        .unwrap();
        assert_eq!(
            security_summaries(&storage)
                .await
                .last()
                .map(String::as_str),
            Some("security settings saved for the install: approval prompts tightened")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_topic_keeps_the_meaning_of_an_inherited_approval_bundle() {
        let (state, storage, root) = fixture().await;
        std::fs::write(
            root.path().join("config.toml"),
            "[tools.bundles]\nediting=['file_edit']",
        )
        .unwrap();
        let topic = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "Orchard".into(),
                slug: "orchard".into(),
            },
        )
        .await
        .unwrap();
        let scope = SettingsScope::Topic { topic_id: topic.id };
        let mut config = state.active_config();
        config
            .runtime
            .tools
            .permissions
            .bundles
            .insert("editing".into(), vec!["file_edit".into()]);
        *state.runtime_config.write().unwrap() = config.clone();
        save_security_settings(
            &state,
            scope.clone(),
            serde_json::from_value(serde_json::json!({"require_approval": ["editing"]})).unwrap(),
        )
        .await
        .unwrap();
        config.runtime.tools.permissions.bundles.remove("editing");
        *state.runtime_config.write().unwrap() = config;
        let error = record_relaxations_set_in_files(&state, Some(topic.id), AGENT)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("editing"));
        save_security_settings(
            &state,
            scope,
            serde_json::from_value(serde_json::json!({"require_approval": ["file_edit"]})).unwrap(),
        )
        .await
        .unwrap();
        record_relaxations_set_in_files(&state, Some(topic.id), AGENT)
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_local_approval_cannot_fall_back_to_another_bundle() {
        // The rule can be in the file that loses the definition or
        // further in, where it was already inherited from that file.
        for (agent, inherited) in [(false, false), (true, false), (true, true)] {
            let (state, storage, root) = fixture().await;
            let topic = TopicStore::create(
                storage.as_ref(),
                NewTopic {
                    name: "Orchard".into(),
                    slug: "orchard".into(),
                },
            )
            .await
            .unwrap();
            let location = topic.location();
            let directory = location.data_dir(root.path());
            std::fs::create_dir_all(&directory).unwrap();
            let topic_file = directory.join("config.toml");
            let agent_file = location.agent_dir(root.path(), "coder").join("config.toml");
            std::fs::create_dir_all(agent_file.parent().unwrap()).unwrap();
            let rule = "[tools]\nrequire_approval = ['review']\n";
            let outer = "[tools.bundles]\nreview = ['file_read']\n";
            let local = "[tools.bundles]\nreview = ['shell']\n";
            let file = if agent { &agent_file } else { &topic_file };
            if agent && !inherited {
                std::fs::write(&topic_file, outer).unwrap();
            } else {
                state
                    .runtime_config
                    .write()
                    .unwrap()
                    .runtime
                    .tools
                    .permissions
                    .bundles
                    .insert("review".into(), vec!["file_read".into()]);
            }
            if inherited {
                std::fs::write(&topic_file, local).unwrap();
                std::fs::write(file, rule).unwrap();
            } else {
                std::fs::write(file, format!("{rule}{local}")).unwrap();
            }
            record_relaxations_set_in_files(&state, Some(topic.id), "coder")
                .await
                .unwrap();
            if inherited {
                std::fs::remove_file(&topic_file).unwrap();
            } else {
                std::fs::write(file, rule).unwrap();
            }
            let refused = record_relaxations_set_in_files(&state, Some(topic.id), "coder")
                .await
                .unwrap_err();
            assert!(refused.to_string().contains("review"));
            std::fs::write(file, "[tools]\nrequire_approval = ['shell']\n").unwrap();
            record_relaxations_set_in_files(&state, Some(topic.id), "coder")
                .await
                .unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_approval_bundle_removed_in_a_file_is_refused_until_its_rule_changes() {
        let (state, _, _root) = fixture().await;
        let mut config = state.active_config();
        config
            .runtime
            .tools
            .permissions
            .bundles
            .insert("editing".into(), vec!["file_edit".into()]);
        config.runtime.tools.permissions.require_approval =
            vec![swage_config::RequireApprovalEntry::Simple("editing".into())];
        *state.runtime_config.write().unwrap() = config.clone();
        record_install_settings_in_force(&state).await.unwrap();

        config.runtime.tools.permissions.bundles.remove("editing");
        *state.runtime_config.write().unwrap() = config.clone();
        let error = record_install_settings_in_force(&state)
            .await
            .expect_err("the tools would stop asking");
        assert!(error.to_string().contains("editing"));
        config.runtime.tools.permissions.require_approval.clear();
        *state.runtime_config.write().unwrap() = config;
        record_install_settings_in_force(&state).await.unwrap();
    }

    /// A bundle on the approval list whose members change under the same
    /// name changes what a turn asks about, and is recorded in its direction.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_changed_approval_bundle_is_recorded() {
        let (state, storage, _root) = fixture().await;
        let mut config = state.active_config();
        config
            .runtime
            .tools
            .permissions
            .bundles
            .insert("editing".into(), vec!["file_edit".into()]);
        config.runtime.tools.permissions.require_approval =
            vec![swage_config::RequireApprovalEntry::Simple("editing".into())];
        *state.runtime_config.write().unwrap() = config.clone();
        record_relaxations_set_in_files(&state, None, AGENT)
            .await
            .expect("record");
        let recorded = security_summaries(&storage).await.len();

        config.runtime.tools.permissions.bundles.insert(
            "editing".into(),
            vec!["file_edit".into(), "file_write".into()],
        );
        *state.runtime_config.write().unwrap() = config;
        record_relaxations_set_in_files(&state, None, AGENT)
            .await
            .expect("record");
        let summaries = security_summaries(&storage).await;
        assert_eq!(summaries.len(), recorded + 1, "{summaries:?}");
        assert_eq!(
            summaries.last().map(String::as_str),
            Some(
                "security settings found in the configuration file for the install: \
                 approval prompts tightened"
            )
        );
        record_relaxations_set_in_files(&state, None, AGENT)
            .await
            .expect("record");
        assert_eq!(
            security_summaries(&storage).await.len(),
            recorded + 1,
            "a change is recorded once"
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
        record_relaxations_set_in_files(&state, None, AGENT)
            .await
            .expect("a file not yet in force does not stop the turn");
        assert!(security_summaries(&storage).await.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_security_save_preserves_a_topic_file_the_turn_resolver_refuses() {
        let (state, storage, root) = fixture().await;
        let topic = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "Orchard".into(),
                slug: "orchard".into(),
            },
        )
        .await
        .unwrap();
        let location = topic.location();
        let dir = location.data_dir(root.path());
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        for (field, body) in [
            (
                "sessions.max_delegation_depth",
                "[sessions]\nmax_delegation_depth = 0\n",
            ),
            ("server.access", "[server]\naccess = \"off\"\n"),
        ] {
            std::fs::write(&path, body).unwrap();

            let error = swage_config::overlay_scope_layers(
                state.active_config(),
                root.path(),
                &location,
                AGENT,
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains(field), "{error}");

            let scope = SettingsScope::Topic { topic_id: topic.id };
            let error = read_security_settings(&state, scope.clone())
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(field), "{error}");
            let error = save_security_settings(
                &state,
                scope,
                save(SecurityOverrides {
                    sandbox_enabled: Some(false),
                    ..Default::default()
                }),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(error.contains(field), "{error}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
            assert!(security_summaries(&storage).await.is_empty());
        }
    }

    /// A topic naming a default model only its agent's catalogue supplies
    /// still reads, so a relaxation in its file is recorded and its turns run.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_topic_leaning_on_its_agents_catalogue_is_still_recorded() {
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
        std::fs::write(
            &topic_config,
            "[models]\ndefault = \"agent-only\"\n\n[sandbox]\nenabled = false\n",
        )
        .unwrap();
        let reading = read_security_settings(&state, SettingsScope::Topic { topic_id: topic.id })
            .await
            .expect("the checks read without the agent's catalogue");
        assert!(!reading.effective.sandbox_enabled);
        for _ in 0..2 {
            record_relaxations_set_in_files(&state, Some(topic.id), AGENT)
                .await
                .expect("reconcile");
        }
        assert_eq!(
            security_summaries(&storage).await,
            [
                "security settings found in the configuration file for topic Orchard: sandbox relaxed"
            ]
        );
    }

    /// An authored agent's own file is a layer its turns run under: a
    /// relaxation in it is recorded once, attributed to the agent, with the
    /// readings the summary compares as its prior and new states; and its
    /// undoing once. Another agent in the same topic is not touched.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_agents_own_file_is_recorded_once_with_the_readings_it_compares() {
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
        let agent_config = topic
            .location()
            .agent_dir(root.path(), "coder")
            .join("config.toml");
        std::fs::create_dir_all(agent_config.parent().unwrap()).unwrap();
        std::fs::write(&agent_config, "[sandbox]\nenabled = false\n").unwrap();
        for _ in 0..2 {
            record_relaxations_set_in_files(&state, Some(topic.id), "coder")
                .await
                .expect("reconcile");
        }
        record_relaxations_set_in_files(&state, Some(topic.id), AGENT)
            .await
            .expect("reconcile");
        std::fs::remove_file(&agent_config).unwrap();
        record_relaxations_set_in_files(&state, Some(topic.id), "coder")
            .await
            .expect("reconcile");

        assert_eq!(
            security_summaries(&storage).await,
            [
                "security settings found in the configuration file for agent coder in topic Orchard: sandbox relaxed",
                "security settings found in the configuration file for agent coder in topic Orchard: sandbox restored",
            ]
        );
        let mut events = storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                entity_kind: Some("security_settings".into()),
                entity_id: Some(format!("{}/agents/coder", topic.id)),
                ..Default::default()
            })
            .await
            .expect("audit read");
        events.sort_by_key(|event| event.created_at);
        let relaxed: SecuritySettingsResponse =
            serde_json::from_value(events[0].metadata["new_state"].clone()).unwrap();
        assert!(!relaxed.effective.sandbox_enabled);
        assert_eq!(relaxed.relaxed[0].relaxed_by, relaxed.scope);
        let before: SecuritySettingsResponse =
            serde_json::from_value(events[0].metadata["prior_state"].clone())
                .expect("the first record carries the reading it was compared with");
        assert!(before.effective.sandbox_enabled);
        assert!(before.relaxed.is_empty());
        assert_eq!(
            events[1].metadata["prior_state"],
            events[0].metadata["new_state"]
        );
    }

    /// A topic's first hand-edit record carries, as its prior state, the
    /// reading its summary was worked out from: the install as it reads now
    /// with nothing of the topic's own, not an empty value.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_first_file_record_carries_the_reading_it_compared() {
        let (state, storage, root) = fixture().await;
        save_security_settings(
            &state,
            SettingsScope::Install,
            serde_json::from_value(serde_json::json!({"sandbox_network": "none"})).unwrap(),
        )
        .await
        .expect("install save");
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
        std::fs::write(&topic_config, "[sandbox]\nenabled = false\n").unwrap();
        record_relaxations_set_in_files(&state, Some(topic.id), AGENT)
            .await
            .expect("reconcile");
        let events = storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                entity_kind: Some("security_settings".into()),
                entity_id: Some(topic.id.to_string()),
                ..Default::default()
            })
            .await
            .expect("audit read");
        let before: SecuritySettingsResponse =
            serde_json::from_value(events[0].metadata["prior_state"].clone())
                .expect("a prior reading");
        assert_eq!(before.scope, SettingsScope::Topic { topic_id: topic.id });
        assert!(before.effective.sandbox_enabled);
        assert_eq!(
            before.effective.sandbox_network,
            swage_protocol::client::settings::SandboxNetwork::None
        );
        assert!(before.overrides.sandbox_enabled.is_none());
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
        record_relaxations_set_in_files(&state, None, AGENT)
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
        record_install_settings_in_force(&state)
            .await
            .expect("audit the reloaded settings at startup");
        let startup = security_summaries(&storage).await;
        assert_eq!(
            startup,
            [
                "security settings saved for the install: approval prompts tightened",
                "security settings found in the configuration file for the install: approval prompts relaxed",
            ]
        );
        record_install_settings_in_force(&state)
            .await
            .expect("audit an unchanged restart");
        record_relaxations_set_in_files(&state, None, AGENT)
            .await
            .expect("audit before a turn");
        assert_eq!(security_summaries(&storage).await, startup);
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

        // The install starts sessions unrestricted; the topic inherits that,
        // attributed to the install.
        save_security_settings(
            &state,
            SettingsScope::Install,
            save(SecurityOverrides {
                permission_preset: Some(PermissionPreset::Unrestricted),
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
        assert_eq!(inherited.relaxed[0].check, SecurityCheck::SessionPreset);
        assert_eq!(inherited.relaxed[0].relaxed_by, SettingsScope::Install);
        assert_eq!(
            inherited.effective.permission_preset,
            PermissionPreset::Unrestricted
        );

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
        assert!(error.to_string().contains("missing a tool name"));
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
        assert!(refused.to_string().contains("cannot be changed per topic"));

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
    /// The sites the browser opens without asking are a list like the
    /// others: applied at once, a topic's in place of the install's, and
    /// recorded by what moved.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_saved_list_of_browser_sites_applies_at_once_and_is_recorded() {
        let (state, storage, _root) = fixture().await;
        let topic = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "Juniper".into(),
                slug: "juniper".into(),
            },
        )
        .await
        .unwrap();
        let sites = |hosts: &[&str]| SaveSecuritySettingsRequest {
            browser_hosts: Some(Some(hosts.iter().map(|host| (*host).to_owned()).collect())),
            ..Default::default()
        };
        save_security_settings(
            &state,
            SettingsScope::Install,
            sites(&["wiki.example.org", "[::1]"]),
        )
        .await
        .unwrap();
        assert_eq!(
            state.active_config().runtime.tools.browser.allow_hosts,
            ["wiki.example.org", "[::1]"]
        );
        let scope = SettingsScope::Topic { topic_id: topic.id };
        let inherited = read_security_settings(&state, scope.clone()).await.unwrap();
        assert_eq!(
            inherited.effective.browser_hosts,
            ["wiki.example.org", "[::1]"]
        );
        let own = save_security_settings(&state, scope, sites(&["192.168.1.20"]))
            .await
            .unwrap();
        assert_eq!(own.effective.browser_hosts, ["192.168.1.20"]);
        assert_eq!(
            security_summaries(&storage).await,
            [
                "security settings saved for the install: sites the browser opens without asking added wiki.example.org and [::1]",
                "security settings saved for topic Juniper: sites the browser opens without asking added 192.168.1.20 and removed wiki.example.org and [::1]",
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_browser_site_no_address_could_name_is_refused() {
        let (state, _, _root) = fixture().await;
        for entry in [
            "",
            "https://wiki.example.org",
            "wiki.example.org:8443",
            "wiki.example.org/start",
            "*.example.org",
            "::1",
        ] {
            save_security_settings(
                &state,
                SettingsScope::Install,
                SaveSecuritySettingsRequest {
                    browser_hosts: Some(Some(vec![entry.to_owned()])),
                    ..Default::default()
                },
            )
            .await
            .expect_err(entry);
        }
    }

    /// An agent granted the tool changes the list as the person does on the
    /// page, for the install and for a topic, and the record names its session.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_agent_with_the_tool_changes_the_browsers_sites() {
        use swage_storage::store::SessionStore;
        use swage_tool::tool::Tool;

        let (state, storage, _root) = fixture().await;
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let base = swage_tool::context::MockToolContext::new("gateway", session.id.to_string());
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        let context = crate::tool_executor::GatewayToolContext::new(
            &base,
            events,
            Arc::clone(&state.storage) as Arc<dyn swage_storage::store::Storage>,
        )
        .with_app_state(Some(state.clone()));
        let tool = crate::tool::security_settings::SecuritySettingsTool;
        let save = async |scope: &str, hosts: serde_json::Value| {
            let read = serde_json::json!({ "action": "read", "scope": scope });
            let read = tool.execute(read, &context).await?;
            // The list as the agent read it: the one set here, or inherited.
            let shown = match &read["overrides"]["browser_hosts"] {
                serde_json::Value::Null => &read["effective"]["browser_hosts"],
                own => own,
            };
            let call = serde_json::json!({
                "action": "save", "scope": scope, "browser_hosts": hosts,
                "list_baseline": { "browser_hosts": shown },
            });
            swage_tool::validation::validate_tool_schema(tool.name(), &tool.parameters(), &call)
                .expect("the tool takes the list");
            tool.execute(call, &context).await
        };

        save("install", serde_json::json!(["wiki.example.org"]))
            .await
            .unwrap();
        assert_eq!(
            state.active_config().runtime.tools.browser.allow_hosts,
            ["wiki.example.org"]
        );
        let own = save("topic", serde_json::json!(["192.168.1.20"]))
            .await
            .unwrap();
        assert_eq!(
            own["effective"]["browser_hosts"],
            serde_json::json!(["192.168.1.20"])
        );
        let cleared = save("topic", serde_json::Value::Null).await.unwrap();
        assert_eq!(
            cleared["effective"]["browser_hosts"],
            serde_json::json!(["wiki.example.org"])
        );
        save("install", serde_json::json!(["https://wiki.example.org"]))
            .await
            .expect_err("an entry the page refuses is refused here");

        let saves: Vec<_> = storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.summary.contains("sites the browser opens"))
            .collect();
        assert_eq!(saves.len(), 3);
        assert!(
            saves
                .iter()
                .all(|event| event.session_id == Some(session.id))
        );
    }

    /// Whatever the page saves, the tool takes: a setting it left out would
    /// be out of reach of a person who has only an agent to change it with.
    #[test]
    fn the_tool_takes_every_setting_the_page_saves() {
        use swage_tool::tool::Tool;

        let keys = |schema: &serde_json::Value| -> std::collections::BTreeSet<String> {
            schema["properties"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect()
        };
        let published: serde_json::Value =
            serde_json::from_str(include_str!("../../swage-protocol/schema/client.json")).unwrap();
        let request = &published["$defs"]["SaveSecuritySettingsRequest"];
        let tool = crate::tool::security_settings::SecuritySettingsTool.parameters();
        let left_out: Vec<_> = keys(request).difference(&keys(&tool)).cloned().collect();
        assert!(left_out.is_empty(), "{left_out:?}");
        let named_by_a_save = tool["oneOf"][1]["anyOf"].to_string();
        // The lists as they were read say what a save changes, and are no
        // setting.
        let settings = keys(request)
            .into_iter()
            .filter(|key| key != "list_baseline");
        for setting in settings {
            assert!(
                named_by_a_save.contains(&format!("\"{setting}\"")),
                "{setting}"
            );
        }
    }

    /// Any way freer than a new install's is a relaxation, and moving
    /// between two of them says which way it went.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_freer_starting_preset_is_a_relaxation_ordered_by_its_freedom() {
        let (state, storage, _root) = fixture().await;
        for preset in [
            PermissionPreset::UnrestrictedButAsks,
            PermissionPreset::Unrestricted,
            PermissionPreset::UnrestrictedButAsks,
            PermissionPreset::NEW_INSTALL,
        ] {
            let saved = save_security_settings(
                &state,
                SettingsScope::Install,
                SaveSecuritySettingsRequest {
                    permission_preset: Some(Some(preset)),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            assert_eq!(
                saved
                    .relaxed
                    .iter()
                    .any(|check| check.check == SecurityCheck::SessionPreset),
                preset != PermissionPreset::NEW_INSTALL
            );
        }
        let movements: Vec<String> = security_summaries(&storage)
            .await
            .into_iter()
            .filter_map(|summary| {
                summary
                    .split_once("session preset ")
                    .map(|(_, m)| m.to_owned())
            })
            .collect();
        assert_eq!(
            movements,
            ["relaxed", "relaxed further", "partly restored", "restored"]
        );
    }
}
