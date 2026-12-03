//! Security-sensitive parts of the configuration cascade.

use std::io;

use serde::{Deserialize, Serialize};
use swage_config::ResolvedConfig;
use swage_config::merge::{PartialConfig, PartialSandboxConfig};
use swage_protocol::client::runtime_settings::{
    PartialBrowserToolConfig, PartialToolPermissionConfig,
};
use swage_protocol::client::security_settings::{SecurityOverrides, SettingsScope};
use uuid::Uuid;

use super::OperatorPolicyStore;

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct PolicyLayer {
    #[serde(flatten)]
    pub overrides: SecurityOverrides,
    pub dangerously_skip_permissions: Option<bool>,
    pub allow_degraded_execution: Option<bool>,
    pub egress_hosts: Option<Vec<String>>,
    pub environment_passthrough: Option<Vec<String>>,
    pub permissions: Option<PartialToolPermissionConfig>,
    pub browser: Option<PartialBrowserToolConfig>,
}

impl PolicyLayer {
    /// Keep the ordinary layer's non-security settings and take each
    /// security-sensitive field from this protected layer.
    pub(crate) fn apply_to_partial(&self, partial: &mut PartialConfig) {
        partial.dangerously_skip_permissions = self.dangerously_skip_permissions;
        partial.permission_preset = self.overrides.permission_preset;
        partial.server.get_or_insert_with(Default::default).access = self.overrides.access_gate;
        partial.sandbox = Some(PartialSandboxConfig {
            enabled: self.overrides.sandbox_enabled,
            allow_degraded_execution: self.allow_degraded_execution,
            network: self.overrides.sandbox_network,
            egress_hosts: self.egress_hosts.clone(),
            environment_passthrough: self.environment_passthrough.clone(),
        });

        let tools = partial.runtime.tools.get_or_insert_with(Default::default);
        tools.permissions = self.permissions.clone().unwrap_or_default();
        tools.permissions.require_approval = self.overrides.require_approval.clone();
        let browser = tools.browser.get_or_insert_with(Default::default);
        browser.binary_path = self
            .browser
            .as_ref()
            .and_then(|browser| browser.binary_path.clone());
        browser.allow_hosts = self
            .browser
            .as_ref()
            .and_then(|browser| browser.allow_hosts.clone());
    }
}

impl OperatorPolicyStore {
    /// Resolve policy entirely from the installation's private scope files.
    /// The ordinary configuration still supplies the runtime catalogue.
    pub(crate) fn apply_policy(
        &self,
        config: &mut ResolvedConfig,
        topic_id: Option<Uuid>,
        agent_id: Option<&str>,
    ) -> io::Result<()> {
        let mut scopes = vec![SettingsScope::Install];
        scopes.extend(topic_id.map(|topic_id| SettingsScope::Topic { topic_id }));
        if let Some(agent_id) =
            agent_id.filter(|id| *id != swage_config::RESERVED_WORKFLOW_AGENT_ID)
        {
            scopes.push(SettingsScope::Agent {
                topic_id,
                agent_id: agent_id.to_owned(),
            });
        }
        let chain = scopes
            .into_iter()
            .map(|scope| {
                let mut partial = PartialConfig::default();
                self.read_layer(&scope)?
                    .unwrap_or_default()
                    .apply_to_partial(&mut partial);
                Ok(partial)
            })
            .collect::<io::Result<Vec<_>>>()?;
        let policy = swage_config::merge::resolve(swage_config::merge::merge_chain(chain));
        config.server.access = policy.server.access;
        config.sandbox = policy.sandbox;
        config.permission_preset = policy.permission_preset;
        config.dangerously_skip_permissions = policy.dangerously_skip_permissions;
        config.runtime.tools.permissions = policy.runtime.tools.permissions;
        config.runtime.tools.browser.binary_path = policy.runtime.tools.browser.binary_path;
        config.runtime.tools.browser.allow_hosts = policy.runtime.tools.browser.allow_hosts;
        Ok(())
    }
}
