//! Security settings as they apply in one scope — the whole install, or one
//! topic — read and written through the settings surface (C69); and, in the
//! audit trail, as an authored agent's own configuration sets them.
//!
//! Every shipped security check is on by default. A scope may relax a check
//! by setting it in its own configuration; what a session in that scope
//! actually runs under is the cascade's result (`effective`), the scope's own
//! settings are `overrides`, and `relaxed` names each check standing below
//! the shipped default and the scope that relaxed it.

use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use super::access::AccessGateMode;
use super::permission::PermissionPreset;
use super::resource::WaitsForYes;
use super::settings::{RequireApprovalEntry, SandboxNetwork};

/// The scope a set of security settings belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[ts(optional_fields = nullable)]
pub enum SettingsScope {
    /// The install: the global configuration every session starts from.
    Install,
    /// One topic: its configuration overlays the install's for its sessions.
    Topic { topic_id: Uuid },
    /// An authored agent's configuration overlays its topic's settings.
    /// An absent topic id here means General. The audit trail records this
    /// layer from the agent's file. The settings surface cannot edit it.
    Agent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional = nullable)]
        topic_id: Option<Uuid>,
        agent_id: String,
    },
}

/// The shipped security checks a scope can relax.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum SecurityCheck {
    /// The per-turn sandbox around shell, Python and file tools.
    Sandbox,
    /// Approval prompts before the high-risk tools run in attended sessions.
    ApprovalPrompts,
    /// The token a client must carry to reach a gateway bound beyond
    /// loopback. Install-wide: it admits a client before any topic is chosen.
    AccessGate,
    /// The preset a new session starts under, relaxed where it is freer than
    /// the one a new install starts on.
    SessionPreset,
    /// What waits for the person's yes before an agent has it.
    WaitsForYes,
    /// The local sockets a sandboxed command is kept from: all but its own
    /// and the few every command needs.
    LocalSockets,
    /// The gateway's environment, of which a command started for an agent
    /// is given only what it needs to run.
    CommandEnvironment,
}

/// One check standing below the shipped default, and where it was relaxed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct RelaxedCheck {
    pub check: SecurityCheck,
    /// The scope whose settings relaxed it: the innermost scope whose own
    /// configuration sets the check — an agent's, a topic's, or the
    /// install's that the others inherit.
    pub relaxed_by: SettingsScope,
    /// What the relaxation is, in the settings page's own words.
    pub detail: String,
}

/// The security checks as a session in the scope runs under them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct EffectiveSecurityChecks {
    pub sandbox_enabled: bool,
    /// What a sandboxed command reaches on the network.
    pub sandbox_network: SandboxNetwork,
    /// The tools an attended session is asked about before they run.
    pub require_approval: Vec<RequireApprovalEntry>,
    /// How a binding beyond loopback gates requests; loopback is never gated.
    pub access_gate: AccessGateMode,
    /// The preset a new session in the scope starts under.
    pub permission_preset: PermissionPreset,
    /// What waits for the person's yes before an agent has it, each by its
    /// name, such as `administrator`; `private` is the
    /// private places together. Where the list applies, changes to the list
    /// or to how freely agents run also wait without being listed.
    #[schemars(with = "Vec<String>")]
    #[ts(type = "Array<string>")]
    pub waits_for_yes: Vec<WaitsForYes>,
    /// Whether what an agent would change in a new session in the scope
    /// waits for the person's yes.
    pub ask_before_changes: bool,
    /// Whether `dangerously_skip_permissions` is set for the scope or the
    /// gateway: questions are skipped, and what waited for a yes is had
    /// without one. A tool denied by name stays denied.
    pub questions_skipped: bool,
    /// The local sockets a sandboxed command may connect to beyond its own,
    /// each a socket or a folder of them, by absolute path or from `~/`.
    pub local_sockets: Vec<String>,
    /// The hosts a sandboxed command reaches without the request judge being
    /// asked, each an exact host or `*.suffix`. Read only while
    /// `sandbox_network` is `proxy`.
    pub egress_hosts: Vec<String>,
    /// The sites an agent's browser opens without the person being asked,
    /// each a host exactly as an address names it, on a private network or
    /// this machine included. The gateway's own address is refused whatever
    /// is listed.
    pub browser_hosts: Vec<String>,
    /// The gateway's environment variables, by name, that every command
    /// started for an agent is also given. The install's alone, set in its
    /// configuration file and read when the gateway starts.
    pub environment_passthrough: Vec<String>,
}

/// What one scope's own configuration says. Each field is absent where the
/// scope leaves the setting to the scope beneath it (a topic to the install,
/// the install to the shipped default).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema, TS)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct SecurityOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub sandbox_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub sandbox_network: Option<SandboxNetwork>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub require_approval: Option<Vec<RequireApprovalEntry>>,
    /// Install scope only; a topic's request carrying it is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub access_gate: Option<AccessGateMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub permission_preset: Option<PermissionPreset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<Vec<String>>")]
    #[ts(optional = nullable, type = "Array<string> | null")]
    pub waits_for_yes: Option<Vec<WaitsForYes>>,
    /// Where this is absent and `permission_preset` is not, the scope's
    /// preset stands alone and nothing waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub ask_before_changes: Option<bool>,
    /// Replaces the list the scope beneath gives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub local_sockets: Option<Vec<String>>,
    /// Replaces the list the scope beneath gives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub egress_hosts: Option<Vec<String>>,
    /// Replaces the list the scope beneath gives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub browser_hosts: Option<Vec<String>>,
}

/// A scope's security settings as the settings surface reads them.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct SecuritySettingsResponse {
    /// Tools currently registered with the gateway, available to the approval picker.
    pub available_tools: Vec<String>,
    pub scope: SettingsScope,
    pub effective: EffectiveSecurityChecks,
    pub overrides: SecurityOverrides,
    pub relaxed: Vec<RelaxedCheck>,
    /// The tools a session in the scope asks about before they run, under any
    /// preset but `unrestricted`: `effective.require_approval` with bundles
    /// expanded and tools the scope denies left out, and the tools that
    /// always ask. Absent from a record made before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub tools_asked_about: Option<Vec<RequireApprovalEntry>>,
    /// The install's checks as its configuration file has them, where a
    /// hand edit left them, or the tools asked about, otherwise than they
    /// run. They take effect when the gateway next starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub after_restart: Option<ChecksAfterRestart>,
}

/// The install's checks as the gateway will run them once it next starts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema, TS)]
pub struct ChecksAfterRestart {
    #[serde(flatten)]
    pub checks: EffectiveSecurityChecks,
    /// The tools a session will ask about, as
    /// `SecuritySettingsResponse::tools_asked_about` gives them now.
    pub tools_asked_about: Vec<RequireApprovalEntry>,
}

/// Changes to a scope's security overrides. Absent fields leave stored
/// overrides unchanged; explicit null clears an override so the scope
/// beneath decides again. Without a baseline a supplied list replaces the scope's stored one.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema, TS)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct SaveSecuritySettingsRequest {
    /// Original entries for each list being edited or reset.
    /// Only differences from the supplied lists are applied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_baseline: Option<SecurityOverrides>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_override"
    )]
    #[ts(optional = nullable)]
    pub sandbox_enabled: Option<Option<bool>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_override"
    )]
    #[ts(optional = nullable)]
    pub sandbox_network: Option<Option<SandboxNetwork>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_override"
    )]
    #[ts(optional = nullable)]
    pub require_approval: Option<Option<Vec<RequireApprovalEntry>>>,
    /// Install scope only; a topic's request carrying it is refused.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_override"
    )]
    #[ts(optional = nullable)]
    pub access_gate: Option<Option<AccessGateMode>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_override"
    )]
    #[ts(optional = nullable)]
    pub permission_preset: Option<Option<PermissionPreset>>,
    /// The edited list. Supply its original entries in list_baseline to keep unrelated changes.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_override"
    )]
    #[schemars(with = "Option<Vec<String>>")]
    #[ts(optional = nullable, type = "Array<string> | null")]
    pub waits_for_yes: Option<Option<Vec<WaitsForYes>>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_override"
    )]
    #[ts(optional = nullable)]
    pub ask_before_changes: Option<Option<bool>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_override"
    )]
    #[ts(optional = nullable)]
    pub local_sockets: Option<Option<Vec<String>>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_override"
    )]
    #[ts(optional = nullable)]
    pub egress_hosts: Option<Option<Vec<String>>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_override"
    )]
    #[ts(optional = nullable)]
    pub browser_hosts: Option<Option<Vec<String>>>,
}

// Serde calls this only for a present field, preserving explicit null as
// Some(None) while the field's default represents omission as None.
#[expect(
    clippy::option_option,
    reason = "serde must distinguish omitted, null and supplied overrides"
)]
fn present_override<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn security_updates_distinguish_absent_null_and_value() {
        let empty: SaveSecuritySettingsRequest =
            serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(empty.sandbox_enabled.is_none());
        assert!(empty.require_approval.is_none());
        assert!(empty.access_gate.is_none());
        assert_eq!(serde_json::to_value(empty).unwrap(), serde_json::json!({}));
        let cleared: SaveSecuritySettingsRequest = serde_json::from_value(serde_json::json!({
            "sandbox_enabled": null,
            "require_approval": null, "access_gate": null
        }))
        .unwrap();
        assert_eq!(cleared.sandbox_enabled, Some(None));
        assert!(matches!(cleared.require_approval, Some(None)));
        assert_eq!(cleared.access_gate, Some(None));
        assert_eq!(
            serde_json::to_value(cleared).unwrap(),
            serde_json::json!({
                "sandbox_enabled": null,
                "require_approval": null, "access_gate": null
            })
        );
        let set: SaveSecuritySettingsRequest = serde_json::from_value(serde_json::json!({
            "sandbox_enabled": false,
            "require_approval": [], "access_gate": "warn"
        }))
        .unwrap();
        assert_eq!(set.sandbox_enabled, Some(Some(false)));
        assert!(set.require_approval.unwrap().unwrap().is_empty());
        assert_eq!(set.access_gate, Some(Some(AccessGateMode::Warn)));
    }
}
