//! Grants for a declared name and delivery to a serving isolate invocation.

use std::sync::Arc;

use async_trait::async_trait;
use swage_plugin::{HostCallFailure, PluginHost};
use swage_protocol::client::plugin::{PluginSummary, SetPluginSecretBinding};
use swage_storage::{
    Storage,
    model::{PluginSecretDeclaration, PluginSecretGrant, PluginSecretGrantChange},
};

use super::{
    Execution, InstalledPlugin, PluginService, PluginServiceError,
    invocation::{EffectError, InvocationCall, InvocationEffect, InvocationLifetime},
};
use crate::config_change::ConfigChangeCaller;
use crate::secret::SecretManager;

impl PluginService {
    pub(super) async fn with_secret_grants(
        &self,
        mut summary: PluginSummary,
    ) -> Result<PluginSummary, PluginServiceError> {
        if !summary.secrets.is_empty() {
            populate_grants(
                &mut summary,
                &self.storage.list_plugin_secret_grants().await?,
            );
        }
        Ok(summary)
    }

    /// Grant or revoke one declared secret, recorded as `caller`'s change.
    /// An agent grants only a secret whose value it already had
    /// ([`crate::secret::an_agent_may_hand_on`]): a plugin's code reads what
    /// it is granted, and an agent may install the plugin it grants to.
    pub(crate) async fn set_secret_binding(
        &self,
        plugin_name: &str,
        request: SetPluginSecretBinding,
        caller: ConfigChangeCaller<'_>,
    ) -> Result<PluginSummary, PluginServiceError> {
        let (revision, name, secret_id) = match request {
            SetPluginSecretBinding::Grant {
                revision,
                name,
                secret_id,
            } => (revision, name, Some(secret_id)),
            SetPluginSecretBinding::Revoke { revision, name } => (revision, name, None),
        };
        if let Some(secret_id) = secret_id
            && caller.made_by_an_agent()
        {
            let held_from_agents = self
                .storage
                .get_secret(secret_id)
                .await?
                .is_none_or(|secret| !crate::secret::an_agent_may_hand_on(&secret));
            if held_from_agents {
                return Err(PluginServiceError::Refused(format!(
                    "`secret_id` names no stored secret, or one an agent may not grant. An \
                     agent grants a plugin only a managed secret owned by \"{}\", which is one \
                     an agent stored, until the person gives it a value themselves: from then \
                     it is theirs. Any other secret is the person's to grant on the Plugins \
                     page.",
                    crate::secret::AGENT_OWNER
                )));
            }
        }
        let _installing = self.install_lock.lock().await;
        let stale = || {
            PluginServiceError::Stale(
                "The plugin revision has changed. Review its current declaration and try again."
                    .into(),
            )
        };
        {
            let installed = self.read();
            let plugin = installed
                .get(plugin_name)
                .ok_or_else(|| PluginServiceError::NotFound(plugin_name.into()))?;
            let active = plugin.require_active()?;
            if active.record.revision != revision {
                return Err(stale());
            }
            if !active
                .manifest
                .secrets
                .iter()
                .any(|secret| secret.name == name)
            {
                return Err(PluginServiceError::Refused(
                    "This revision does not declare that secret.".into(),
                ));
            }
            if secret_id.is_some() && !matches!(active.execution, Ok(Execution::Isolate(_))) {
                return Err(PluginServiceError::Refused(
                    "Only a serving isolate can be granted a secret.".into(),
                ));
            }
        }
        let (source, session_id) = caller.audit_fields();
        let declaration = PluginSecretDeclaration {
            plugin_name: plugin_name.into(),
            revision,
            name,
        };
        match self
            .storage
            .set_plugin_secret_grant(&declaration, secret_id, source, session_id)
            .await?
        {
            PluginSecretGrantChange::Applied => {
                // Read both current enablement and current grants for the returned summary.
                let summary = self
                    .read()
                    .get(plugin_name)
                    .map(InstalledPlugin::summary)
                    .ok_or_else(|| PluginServiceError::NotFound(plugin_name.into()))?;
                self.with_secret_grants(summary).await
            }
            PluginSecretGrantChange::StaleRevision => Err(stale()),
            PluginSecretGrantChange::UnavailableSecret => Err(PluginServiceError::Refused(
                "Choose an active secret scoped to this plugin or to the installation.".into(),
            )),
        }
    }
}

pub(super) fn populate_grants(summary: &mut PluginSummary, grants: &[PluginSecretGrant]) {
    for grant in grants.iter().filter(|grant| {
        grant.declaration.plugin_name == summary.name
            && grant.declaration.revision == summary.revision
    }) {
        if let Some(secret) = summary
            .secrets
            .iter_mut()
            .find(|secret| secret.name == grant.declaration.name)
        {
            secret.secret_id = Some(grant.secret_id);
        }
    }
}

pub(super) async fn read_secret(
    storage: &Arc<dyn Storage>,
    lifetime: &InvocationLifetime,
    name: &str,
) -> Result<String, HostCallFailure> {
    lifetime
        .effect(SecretRead {
            storage: Arc::clone(storage),
            name: name.into(),
        })
        .await
}

struct SecretRead {
    storage: Arc<dyn Storage>,
    name: String,
}

fn unavailable() -> HostCallFailure {
    HostCallFailure {
        name: "HostCapabilityError".into(),
        message: "This invocation has no active grant for the declared secret.".into(),
    }
}

fn failed() -> HostCallFailure {
    HostCallFailure {
        name: "HostUnavailableError".into(),
        message: "The declared secret could not be delivered.".into(),
    }
}

#[async_trait]
impl InvocationEffect for SecretRead {
    type Output = String;

    async fn run(&mut self, call: &InvocationCall) -> Result<String, HostCallFailure> {
        let declaration = PluginSecretDeclaration {
            plugin_name: call.plugin.clone(),
            revision: call.revision,
            name: self.name.clone(),
        };
        let reference = self
            .storage
            .plugin_secret_reference(&declaration, call.session_id)
            .await
            .map_err(|_| failed())?
            .ok_or_else(unavailable)?;
        let manager = SecretManager::new(Arc::clone(&self.storage));
        let resolved = manager
            .resolve_for_session(&reference, call.session_id)
            .await
            .map_err(|_| failed())?;

        // Require the value we resolved to have masking coverage. The isolate
        // keeps this exact value covered at its boundary until the call ends,
        // even if the inventory is refreshed, rotated or revoked meanwhile.
        let registered = manager.known_values().await.map_err(|_| failed())?;
        if !registered.contains(&resolved.value) {
            return Err(failed());
        }

        let receipt = call.secret_delivery(&self.name, resolved.record.id);
        if !self
            .storage
            .record_plugin_secret_delivery(&declaration, &resolved.record, receipt)
            .await
            .map_err(|_| failed())?
        {
            return Err(unavailable());
        }
        Ok(resolved.value)
    }

    async fn settle(
        &mut self,
        _: &InvocationCall,
        _: &Result<Self::Output, EffectError>,
    ) -> Result<(), HostCallFailure> {
        Ok(())
    }
}

/// Provider translators use the same secret boundary without session tools.
pub(super) struct SecretOnlyHost {
    pub(super) storage: Arc<dyn Storage>,
    pub(super) lifetime: InvocationLifetime,
    /// A wrapper's call retains the exact values it received for masking its
    /// output, even when the registered inventory is refreshed during it.
    pub(super) delivered_values: Option<Arc<std::sync::Mutex<Vec<String>>>>,
    /// Whether the invocation builds a request to an address an agent set,
    /// where it is handed no secret the person granted: a granted secret
    /// goes only to an address the person chose.
    pub(super) granted_secrets_withheld: bool,
}

#[async_trait]
impl PluginHost for SecretOnlyHost {
    async fn call_tool(
        &self,
        _: &str,
        _: serde_json::Value,
    ) -> Result<serde_json::Value, HostCallFailure> {
        Err(HostCallFailure {
            name: "HostCapabilityError".into(),
            message: "This invocation has no tools.".into(),
        })
    }

    async fn read_secret(&self, name: &str) -> Result<String, HostCallFailure> {
        if self.granted_secrets_withheld {
            return Err(HostCallFailure {
                name: "HostCapabilityError".into(),
                message: "This request goes to an address an agent set, and a secret the person \
                          granted goes only to an address the person chose. They can trust this \
                          address in Settings."
                    .into(),
            });
        }
        let value = read_secret(&self.storage, &self.lifetime, name).await?;
        if let Some(delivered) = &self.delivered_values {
            let mut delivered = delivered
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !delivered.contains(&value) {
                delivered.push(value.clone());
            }
        }
        Ok(value)
    }

    fn log(&self, message: &str) {
        tracing::info!(plugin = %self.lifetime.plugin, "{message}");
    }

    fn invocation_stop(&self) -> Option<tokio_util::sync::CancellationToken> {
        Some(self.lifetime.execution_token())
    }
}
