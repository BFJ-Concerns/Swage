//! Granted tool through which an agent lists the installed plugins,
//! installs a package, enables, disables or removes a plugin, and grants or
//! revokes a secret a plugin declares, when the person asks it to.
//!
//! A conversational front on `crate::plugin::installation`, the service the
//! settings surface installs and enables through: the same checks, the same
//! audit records, attributed to the calling session. Installing or enabling
//! admits code that runs outside the sandbox (`CallEffect::Admit`), so a
//! session that reviews calls asks about it even in a sandboxed turn;
//! disabling is an ordinary action (`CallEffect::Act`). The question the
//! person is asked carries what the call would install or switch on — the
//! package, its grants, its tools and hooks, and where it attaches in the
//! turn (`Tool::approval_note`). An install reads its package only from a
//! place the session may already read, so the question shows the package
//! the install would read, or says why the install will be refused.

mod definition;
#[cfg(test)]
mod tests;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_protocol::client::plugin::{
    PluginInstallEnablement, PluginServiceState, PluginSummary, ProvidedReplyControl,
    ProvidedWebAction, SetPluginSecretBinding,
};
use swage_protocol::client::question::LocationAccess;
use swage_protocol::client::turn_graph::GraphPlacement;
use swage_tool::{
    approval_subject::{ReviewedVersion, VersionReview},
    context::ToolContext,
    normalisation::without_ignored_arguments,
    session_policy::CallEffect,
    tool::AboutOtherTools,
};
use uuid::Uuid;

use crate::config_change::ConfigChangeCaller;
use crate::plugin::{
    PluginServiceError,
    control_account::{ControlSettings, Prospect},
    function::FunctionKind,
    installation,
};
use crate::state::AppState;
use crate::tool::workspace::{location_approval_error, resolve_context_path};
use crate::tool_executor::GatewayToolContext;

pub struct PluginPackageTool;

pub(crate) const NAME: &str = "plugin_package";

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    List,
    Install {
        source_path: String,
        #[serde(flatten)]
        scope: ScopeArguments,
    },
    Enable {
        plugin: String,
        #[serde(flatten)]
        scope: ScopeArguments,
    },
    Disable {
        plugin: String,
        #[serde(flatten)]
        scope: ScopeArguments,
    },
    Remove {
        plugin: String,
    },
    GrantSecret {
        plugin: String,
        revision: u32,
        secret_name: String,
        secret_id: Uuid,
    },
    RevokeSecret {
        plugin: String,
        revision: u32,
        secret_name: String,
    },
}

#[derive(Deserialize)]
struct ScopeArguments {
    scope: Option<Scope>,
    topic_id: Option<Uuid>,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Scope {
    Topic,
    Install,
    None,
}

/// The topic a resolved scope names; none for the whole install.
fn topic_of(target: &PluginInstallEnablement) -> Option<Uuid> {
    match target {
        PluginInstallEnablement::Topic { topic_id } => Some(*topic_id),
        PluginInstallEnablement::Install | PluginInstallEnablement::Unchanged => None,
    }
}

#[async_trait]
impl VersionReview for PluginPackageTool {
    async fn inspect(
        &self,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Option<ReviewedVersion>, ToolError> {
        let Request::Install { source_path, scope } =
            serde_json::from_value(params.clone()).map_err(|e| invalid(e.to_string()))?
        else {
            return Ok(None);
        };
        let (identity, note) = inspect_install(ctx, &source_path, scope).await?;
        Ok(Some(ReviewedVersion::new(&identity, note)))
    }
}

#[async_trait]
impl super::Tool for PluginPackageTool {
    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        definition::DESCRIPTION
    }

    fn about_other_tools(&self) -> &[AboutOtherTools] {
        &[AboutOtherTools {
            tools: &["secret"],
            text: ", and a secret is stored with `secret`",
        }]
    }

    fn parameters(&self) -> Value {
        definition::parameters()
    }

    fn normalise_call(&self, params: Value) -> Value {
        without_ignored_arguments(params, "action", definition::IGNORED)
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    fn effect(&self, params: &Value) -> CallEffect {
        match params["action"].as_str() {
            Some("list") => CallEffect::Observe,
            Some("disable" | "remove" | "revoke_secret") => CallEffect::Act,
            _ => CallEffect::Admit,
        }
    }

    fn version_review(&self) -> Option<&dyn VersionReview> {
        Some(self)
    }

    async fn approval_note(&self, params: &Value, context: &dyn ToolContext) -> Option<String> {
        let request: Request = serde_json::from_value(params.clone()).ok()?;
        let state = gateway_state(context).ok()?;
        match request {
            Request::List => None,
            Request::Install { source_path, scope } => {
                Some(match inspect_install(context, &source_path, scope).await {
                    Ok((_, note)) => note,
                    Err(error) => format!("The install will be refused: {error}"),
                })
            }
            Request::Enable { plugin, scope } => {
                let target = resolve(state, context, scope, false).await.ok()?;
                Some(enablement_note(state, &plugin, &target, context.session_id(), true).await)
            }
            Request::Disable { plugin, scope } => {
                let target = resolve(state, context, scope, false).await.ok()?;
                Some(enablement_note(state, &plugin, &target, context.session_id(), false).await)
            }
            Request::Remove { plugin } => {
                let mut lines = vec![format!(
                    "Remove plugin {plugin}: its tools, steps and hooks stop serving everywhere, and \
                     its enablement, secret grants and settings are cleared."
                )];
                if let Ok(Some(mut installed)) = installed_plugin(state, &plugin).await {
                    describe_controls(
                        state,
                        &PluginInstallEnablement::Install,
                        context.session_id(),
                        &mut lines,
                        controls_of(&mut installed),
                        Prospect::Remove { plugin: &plugin },
                    )
                    .await;
                }
                Some(lines.join("\n"))
            }
            Request::GrantSecret {
                plugin,
                secret_name,
                secret_id,
                ..
            } => Some(format!(
                "Grant plugin {plugin} the stored secret {secret_id} as {secret_name}: the \
                 plugin's code can read its value."
            )),
            Request::RevokeSecret { .. } => None,
        }
    }

    async fn execute(&self, params: Value, context: &dyn ToolContext) -> Result<Value, ToolError> {
        let request: Request =
            serde_json::from_value(params).map_err(|error| invalid(error.to_string()))?;
        let state = gateway_state(context)?;
        let session_id = context.session_id().parse::<Uuid>().ok();
        match request {
            Request::List => {
                // A browser control is settled for a topic, so the listing
                // answers for the topic this conversation is in.
                let topic_id = match session_id {
                    Some(id) => state
                        .storage
                        .get_session(id)
                        .await
                        .ok()
                        .flatten()
                        .map(|session| session.topic_id),
                    None => None,
                };
                let listed = installation::list_for_topic(state, topic_id)
                    .await
                    .map_err(service_error)?;
                Ok(json!({
                    "plugins": listed.plugins.iter().map(|plugin| {
                        plugin_view(plugin, ControlsIn::Conversation(topic_id))
                    }).collect::<Vec<_>>()
                }))
            }
            Request::Install { source_path, scope } => {
                let source = readable_source(context, &source_path)
                    .await
                    .map_err(invalid)?;
                let target = resolve(state, context, scope, true).await?;
                let summary = installation::install_for_session(
                    state,
                    &source,
                    target.clone(),
                    session_id,
                    context.reviewed_version(),
                )
                .await
                .map_err(service_error)?;
                let topic_id = topic_of(&target);
                let changed = match target {
                    _ if !summary.provides.provider_wrappers.is_empty() => format!(
                        "Installed plugin {} revision {}. Enablement is unchanged. Provider calls use the wrapper list in force, which names exact revisions.",
                        summary.name, summary.revision
                    ),
                    PluginInstallEnablement::Unchanged => format!(
                        "Installed plugin {} revision {}; its enablement is unchanged.",
                        summary.name, summary.revision
                    ),
                    target => format!(
                        "Installed plugin {} revision {} and enabled it for {}.",
                        summary.name,
                        summary.revision,
                        installation::scope_label(topic_of(&target))
                    ),
                };
                Ok(
                    json!({ "changed": changed, "plugin": plugin_view(&summary, ControlsIn::Target(topic_id)) }),
                )
            }
            Request::Enable { plugin, scope } => {
                switch(state, context, &plugin, scope, true, session_id).await
            }
            Request::Disable { plugin, scope } => {
                switch(state, context, &plugin, scope, false, session_id).await
            }
            Request::Remove { plugin } => {
                let caller = ConfigChangeCaller::from_tool(NAME, context)?;
                installation::remove(state, &plugin, caller)
                    .await
                    .map_err(service_error)?;
                Ok(json!({ "changed": format!("Removed plugin {plugin}.") }))
            }
            Request::GrantSecret {
                plugin,
                revision,
                secret_name,
                secret_id,
            } => {
                let request = SetPluginSecretBinding::Grant {
                    revision,
                    name: secret_name.clone(),
                    secret_id,
                };
                let summary = bind(state, context, &plugin, request).await?;
                Ok(json!({
                    "changed": format!("Granted plugin {plugin} the secret {secret_id} as {secret_name}."),
                    "plugin": plugin_view(&summary, ControlsIn::Target(None)),
                }))
            }
            Request::RevokeSecret {
                plugin,
                revision,
                secret_name,
            } => {
                let request = SetPluginSecretBinding::Revoke {
                    revision,
                    name: secret_name.clone(),
                };
                let summary = bind(state, context, &plugin, request).await?;
                Ok(json!({
                    "changed": format!("Revoked plugin {plugin}'s secret {secret_name}."),
                    "plugin": plugin_view(&summary, ControlsIn::Target(None)),
                }))
            }
        }
    }
}

/// Grant or revoke one of `plugin`'s declared secrets, as the Plugins page
/// does, recorded against the calling session.
async fn bind(
    state: &AppState,
    context: &dyn ToolContext,
    plugin: &str,
    request: SetPluginSecretBinding,
) -> Result<PluginSummary, ToolError> {
    let caller = ConfigChangeCaller::from_tool(NAME, context)?;
    let summary = state
        .plugins
        .set_secret_binding(plugin, request, caller)
        .await
        .map_err(service_error)?;
    Ok(installation::with_placements(state, summary, None).await)
}

/// Enable or disable `plugin` where `scope` resolves to.
async fn switch(
    state: &AppState,
    context: &dyn ToolContext,
    plugin: &str,
    scope: ScopeArguments,
    enabled: bool,
    session_id: Option<Uuid>,
) -> Result<Value, ToolError> {
    let topic_id = topic_of(&resolve(state, context, scope, false).await?);
    let summary = installation::set_enablement(state, plugin, topic_id, enabled, session_id)
        .await
        .map_err(service_error)?;
    let changed = format!(
        "{} plugin {} for {}.",
        if enabled { "Enabled" } else { "Disabled" },
        summary.name,
        installation::scope_label(topic_id)
    );
    Ok(json!({ "changed": changed, "plugin": plugin_view(&summary, ControlsIn::Target(topic_id)) }))
}

fn gateway_state(context: &dyn ToolContext) -> Result<&AppState, ToolError> {
    super::require_gateway_state(
        context,
        NAME,
        "Plugins can be managed only in a gateway session.",
    )
    .map_err(ToolError::before_execution)
}

/// The scope a call names, or the default: this conversation's topic, or
/// the whole install for a conversation outside any topic.
async fn resolve(
    state: &AppState,
    context: &dyn ToolContext,
    arguments: ScopeArguments,
    installing: bool,
) -> Result<PluginInstallEnablement, ToolError> {
    match (arguments.scope, arguments.topic_id) {
        (Some(Scope::Install), None) => Ok(PluginInstallEnablement::Install),
        (Some(Scope::None), None) if installing => Ok(PluginInstallEnablement::Unchanged),
        (Some(Scope::None), _) if !installing => Err(invalid(
            "Use scope none only with install; enable and disable take topic or install.".into(),
        )),
        (Some(Scope::Install | Scope::None), Some(_)) => {
            Err(invalid("Use topic_id only with scope topic.".into()))
        }
        (Some(Scope::Topic) | None, Some(topic_id)) => {
            Ok(PluginInstallEnablement::Topic { topic_id })
        }
        (scope, None) => {
            let (topic_id, location, _) =
                super::knowledge::session_topic(NAME, state, context).await?;
            match (scope, location.is_general()) {
                (None, true) => Ok(PluginInstallEnablement::Install),
                (_, false) => Ok(PluginInstallEnablement::Topic { topic_id }),
                (Some(_), true) => Err(invalid(
                    "This conversation has no topic. Name one with topic_id, or use scope install."
                        .into(),
                )),
            }
        }
    }
}

fn invalid(message: String) -> ToolError {
    ToolError::InvalidParameters {
        name: NAME.into(),
        message,
    }
    .before_execution()
}

fn service_error(error: PluginServiceError) -> ToolError {
    match error {
        PluginServiceError::Refused(_)
        | PluginServiceError::NotFound(_)
        | PluginServiceError::TopicNotFound(_)
        | PluginServiceError::Stale(_) => invalid(error.to_string()),
        PluginServiceError::Storage(_) => ToolError::ExecutionFailed {
            name: NAME.into(),
            message: format!(
                "The plugin records could not be accessed ({error}). Check with list before repeating the call."
            ),
        },
    }
}

enum ControlsIn {
    Conversation(Option<Uuid>),
    Target(Option<Uuid>),
}

/// A plugin as the agent reads it: what it is, where it serves, what it
/// can do and where it attaches.
fn plugin_view(plugin: &PluginSummary, scope: ControlsIn) -> Value {
    let (topic_id, choice) = match scope {
        ControlsIn::Conversation(id) => (id, "served_in_this_topic_by"),
        ControlsIn::Target(id) => (id, "served_in_target_topic_by"),
    };
    json!({
        "controls_topic_id": topic_id,
        "name": plugin.name,
        "version": plugin.version,
        "revision": plugin.revision,
        "description": plugin.description,
        "loads": match &plugin.service {
            PluginServiceState::Failed { reason } => json!({ "ok": false, "reason": reason }),
            PluginServiceState::Inactive => {
                json!({ "ok": false, "reason": "no active revision; install the package again to serve it" })
            }
            _ => json!({ "ok": true }),
        },
        "enabled_for_install": plugin.enabled_for_install,
        "enabled_topics": plugin.enabled_topics,
        "disabled_topics": plugin.disabled_topics,
        "grants": plugin.grants,
        "tools": plugin.provides.tools.iter().map(|tool| &tool.name).collect::<Vec<_>>(),
        "steps": plugin.provides.slots,
        "hooks": plugin.provides.hooks,
        "browser_controls": plugin.provides.web_actions.iter().map(|action| json!({
            "name": action.name,
            "control": action.label,
            "served_for_install_by": action.installation_choice,
            (choice): action.topic_choice,
        })).collect::<Vec<_>>(),
        "reply_controls": plugin.provides.reply_controls.iter().map(|button| json!({
            "name": button.name,
            "button": button.label,
            "served_for_install_by": button.installation_choice,
            (choice): button.topic_choice,
        })).collect::<Vec<_>>(),
        "secrets": plugin.secrets.iter().map(|secret| json!({
            "name": secret.name,
            "description": secret.description,
            "granted_secret_id": secret.secret_id,
        })).collect::<Vec<_>>(),
        "settings_sections": plugin
            .provides
            .settings_sections
            .iter()
            .map(|section| &section.name)
            .collect::<Vec<_>>(),
        "placements": plugin.placements.iter().map(|placement| json!({
            "placement": placement.placement,
            "outcome": placement.outcome.as_ref().map_or_else(
                || json!({ "status": "inactive" }),
                |outcome| json!(outcome),
            ),
        })).collect::<Vec<_>>(),
    })
}

/// A wire enum's own spelling.
fn spelling(value: impl serde::Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn placement_line(placement: &GraphPlacement) -> String {
    match placement {
        GraphPlacement::Step { id, slot, position } => {
            format!("step {id} {} {}", spelling(position), spelling(slot))
        }
        GraphPlacement::Hook { point, mode } => {
            format!("hook at {} ({})", spelling(point), spelling(mode))
        }
    }
}

fn list_or_none(items: Vec<String>) -> String {
    if items.is_empty() {
        "none".to_owned()
    } else {
        items.join(", ")
    }
}

async fn scope_line(state: &AppState, target: &PluginInstallEnablement) -> String {
    match *target {
        PluginInstallEnablement::Install => "the whole install".to_owned(),
        PluginInstallEnablement::Unchanged => {
            "nowhere new: its enablement stays as it is".to_owned()
        }
        PluginInstallEnablement::Topic { topic_id } => {
            match state.topic_store.get(topic_id).await {
                Ok(Some(topic)) => format!("the topic \"{}\" ({topic_id})", topic.name),
                _ => format!("topic {topic_id}"),
            }
        }
    }
}

/// The package directory `source_path` names, where the session may already
/// read it: in its own places, or in a place a remembered answer has allowed
/// it to read. A place outside those is refused rather than asked about
/// here: a place granted after the install's question would let the install
/// read a package the question could not show, so the caller opens the
/// place first with a read of its own, and the install's question then
/// shows the package. The refusal names no more of the filesystem than the
/// request did.
async fn readable_source(
    context: &dyn ToolContext,
    source_path: &str,
) -> Result<std::path::PathBuf, String> {
    let requested = source_path.trim();
    if requested.is_empty() {
        return Err("source_path must name the package directory.".into());
    }
    if let Ok(resolved) = resolve_context_path(context, requested) {
        return Ok(resolved.path);
    }
    if let Some(path) = through_remembered_read(context, requested).await {
        return Ok(path);
    }
    let reason = match resolve_context_path(context, ".") {
        // The session's own places cannot be resolved: say which.
        Err(error) => error,
        Ok(_) => format!("{requested} is not in a place this conversation may already read"),
    };
    Err(format!(
        "{reason}. install reads a package only from a place this conversation may already \
         read. List the package directory from a shell first, with `folder.read:<path>` in \
         that call's `needs`, and install from it once the person allows it for this \
         conversation."
    ))
}

/// `requested` reached through the root a remembered answer opens for
/// reading: the root the turn's location gate would pass a read through
/// without asking (`question::remembered_location_root`).
async fn through_remembered_read(
    context: &dyn ToolContext,
    requested: &str,
) -> Option<std::path::PathBuf> {
    let gateway = context.as_any().downcast_ref::<GatewayToolContext>()?;
    let state = gateway.app_state()?;
    let session_id = context.session_id().parse::<Uuid>().ok()?;
    let ToolError::RequiresLocationApproval { request: asked } =
        location_approval_error(NAME, context, requested, LocationAccess::Read, true)
    else {
        return None;
    };
    let root = crate::question::remembered_location_root(
        state,
        session_id,
        gateway.answer_place(session_id).as_ref(),
        std::path::Path::new(&asked.path),
        LocationAccess::Read,
        asked.within_private.as_deref().map(std::path::Path::new),
        gateway.handed_on(),
    )
    .await?;
    resolve_context_path(&gateway.clone().with_allowed_path(root), requested)
        .ok()
        .map(|resolved| resolved.path)
}

/// An installed plugin's name and the controls of the page it declares.
fn controls_of(
    plugin: &mut PluginSummary,
) -> (&str, &mut [ProvidedWebAction], &mut [ProvidedReplyControl]) {
    (
        &plugin.name,
        &mut plugin.provides.web_actions,
        &mut plugin.provides.reply_controls,
    )
}

/// The controls of the page a change touches, each with who serves it once
/// the change (`after`) is made: the account the Plugins page gives. A
/// change to one topic is accounted for there. Any other is accounted for
/// under the installation's settings and in the topic of the conversation
/// asking, where a setting of the topic's own can make the answer another.
async fn describe_controls(
    state: &AppState,
    target: &PluginInstallEnablement,
    session_id: &str,
    lines: &mut Vec<String>,
    (name, actions, buttons): (&str, &mut [ProvidedWebAction], &mut [ProvidedReplyControl]),
    after: Prospect<'_>,
) {
    if actions.is_empty() && buttons.is_empty() {
        return;
    }
    let session = match session_id.parse() {
        Ok(id) => state.storage.get_session(id).await.ok().flatten(),
        Err(_) => None,
    };
    let changed_topic = topic_of(target);
    let topic_id = changed_topic.or(session.as_ref().map(|session| session.topic_id));
    let settings = ControlSettings::read_with(state, topic_id, None, Some(after)).await;
    settings.describe(name, actions, buttons);
    let agent_settings = match &session {
        Some(session) if Some(session.topic_id) == topic_id => Some((
            session.agent_id.clone(),
            ControlSettings::read_with(state, topic_id, Some(&session.agent_id), Some(after)).await,
        )),
        _ => None,
    };
    let leaving = matches!(
        after,
        Prospect::Remove { .. } | Prospect::Switch { enabled: false, .. }
    );
    describe_account(
        lines,
        (name, actions, buttons),
        changed_topic.is_some(),
        topic_id,
        agent_settings.as_ref(),
        leaving,
    );
}

fn describe_account(
    lines: &mut Vec<String>,
    (name, actions, buttons): (&str, &[ProvidedWebAction], &[ProvidedReplyControl]),
    topic_only: bool,
    topic_id: Option<Uuid>,
    agent_settings: Option<&(String, ControlSettings)>,
    leaving: bool,
) {
    if actions.is_empty() && buttons.is_empty() {
        return;
    }
    if let Some(id) = topic_id {
        lines.push(format!("Controls in topic {id}"));
    }
    let unread = "could not read settings";
    let account = |label: &str,
                   kind: FunctionKind,
                   control: &str,
                   shared: bool,
                   installation: &Option<String>,
                   topic: &Option<String>| {
        let mut said = Vec::new();
        if topic_only {
            said.push(format!(
                "• {label} — topic setting: {}",
                topic.as_deref().unwrap_or(unread)
            ));
        } else {
            said.push(format!(
                "• {label} — installation setting: {}",
                installation.as_deref().unwrap_or(unread)
            ));
            if topic_id.is_some() {
                said.push(format!(
                    "  In this conversation’s topic: {}",
                    topic.as_deref().unwrap_or(unread)
                ));
            }
        }
        if let Some((agent, effective)) = agent_settings {
            let agent_choice = effective.topic_choice(name, kind, control, shared);
            if agent_choice != *topic {
                said.push(format!(
                    "  For agent {agent}: {}",
                    agent_choice.as_deref().unwrap_or(unread)
                ));
            }
        }
        said
    };
    if !actions.is_empty() {
        lines.push(
            if leaving {
                "Browser controls this plugin can replace, and who serves each afterwards:"
            } else {
                "Browser controls this plugin can replace when enabled and selected:"
            }
            .into(),
        );
        for action in actions {
            lines.extend(account(
                &action.label,
                FunctionKind::WebAction,
                &action.name,
                true,
                &action.installation_choice,
                &action.topic_choice,
            ));
        }
    }
    if !buttons.is_empty() {
        lines
            .push("Buttons this plugin puts under a reply, and who serves each afterwards:".into());
        for button in buttons {
            lines.extend(account(
                &button.label,
                FunctionKind::ReplyControl,
                &button.name,
                button.shared,
                &button.installation_choice,
                &button.topic_choice,
            ));
            let access = if button.shared { "Shared" } else { "Private" };
            let field = button
                .text_label
                .as_ref()
                .map(|label| format!(" with text field “{label}”"))
                .unwrap_or_default();
            lines.push(format!("  {access} button{field}."));
        }
    }
    lines.push(
        if topic_only {
            "Agents can have their own settings. Conversations keep their previous choices."
        } else {
            "Topic and agent settings can differ. Conversations keep their previous choices."
        }
        .into(),
    );
}

/// Take the identity and the question from the same package and settings.
async fn inspect_install(
    context: &dyn ToolContext,
    source: &str,
    scope: ScopeArguments,
) -> Result<(Value, String), ToolError> {
    let state = gateway_state(context)?;
    let target = resolve(state, context, scope, true).await?;
    let path = readable_source(context, source).await.map_err(invalid)?;
    let (manifest, digest) = installation::inspect(&path).await.map_err(service_error)?;
    let review = {
        let _installing = state.plugins.hold_installs().await;
        installation::Review::read(
            state,
            &manifest,
            &digest,
            &target,
            context.session_id().parse().ok(),
        )
        .await
        .map_err(service_error)?
    };
    let preview = &review.preview;
    let mut lines = vec![format!(
        "Install plugin {} {} from {}: {}",
        manifest.name,
        manifest.version,
        path.display(),
        manifest.description
    )];
    lines.push(match preview.replaced_revision {
        Some(revision) => {
            format!("It replaces revision {revision} across the installation.")
        }
        None => "It is a new plugin.".to_owned(),
    });
    lines.extend(preview.provider_call_effects.iter().cloned());
    lines.push(format!("Runs as: {}", manifest.profile().as_str()));
    lines.push(format!("Grants: {}", list_or_none(preview.grants.clone())));
    lines.push(format!(
        "Tools: {}",
        list_or_none(
            manifest
                .provides
                .tools
                .iter()
                .map(|tool| tool.name.clone())
                .collect()
        )
    ));
    lines.push(format!(
        "Hooks: {}",
        list_or_none(
            manifest
                .provides
                .hooks
                .iter()
                .map(|hook| format!("{} ({})", hook.point, hook.mode))
                .collect()
        )
    ));
    lines.push(format!(
        "Places in the turn: {}",
        list_or_none(
            manifest
                .graph
                .placements()
                .iter()
                .map(placement_line)
                .collect()
        )
    ));
    let topic_only = topic_of(&preview.enable).is_some();
    if !preview.removed_web_actions.is_empty() || !preview.removed_reply_controls.is_empty() {
        lines.push("This revision stops offering the following controls:".into());
        describe_account(
            &mut lines,
            (
                &manifest.name,
                &preview.removed_web_actions,
                &preview.removed_reply_controls,
            ),
            topic_only,
            preview.controls_topic_id,
            review.agent.as_ref(),
            true,
        );
    }
    describe_account(
        &mut lines,
        (
            &manifest.name,
            &preview.web_actions,
            &preview.reply_controls,
        ),
        topic_only,
        preview.controls_topic_id,
        review.agent.as_ref(),
        false,
    );
    if !manifest.secrets.is_empty() {
        lines.push(format!(
            "Secrets it asks for: {}",
            list_or_none(
                manifest
                    .secrets
                    .iter()
                    .map(|secret| secret.name.clone())
                    .collect()
            )
        ));
    }
    if preview.provider_wrappers.is_empty() {
        lines.push(format!(
            "Enables it for: {}",
            scope_line(state, &preview.enable).await
        ));
    } else {
        lines.push(format!(
            "Provider call wrappers: {}. Enablement stays unchanged.",
            preview.provider_wrappers.join(", ")
        ));
    }
    if preview.replaced_revision.is_some() {
        lines.push(format!("Installation default after the upgrade: {}. Topics switched on separately: {}. Topics switched off separately: {}.",
            if preview.enabled_for_install { "on" } else { "off" },
            list_or_none(preview.enabled_topics.iter().map(ToString::to_string).collect()),
            list_or_none(preview.disabled_topics.iter().map(ToString::to_string).collect())));
    }
    Ok((review.identity(), lines.join("\n")))
}

/// The installed plugin named `name`, as the plugin service holds it. This
/// reads the installed set without composing the turn graph, so preparing a
/// question records nothing.
async fn installed_plugin(
    state: &AppState,
    name: &str,
) -> Result<Option<PluginSummary>, PluginServiceError> {
    Ok(state
        .plugins
        .list()
        .await?
        .plugins
        .into_iter()
        .find(|plugin| plugin.name == name))
}

/// What enabling or disabling the installed plugin `name` would switch on
/// or off.
async fn enablement_note(
    state: &AppState,
    name: &str,
    target: &PluginInstallEnablement,
    session_id: &str,
    enabled: bool,
) -> String {
    let scope = scope_line(state, target).await;
    let mut plugin = match installed_plugin(state, name).await {
        Ok(Some(plugin)) => plugin,
        Ok(None) => {
            return format!("No plugin named {name} is installed; the call will be refused.");
        }
        Err(error) => {
            return format!(
                "{} plugin {name} for {scope}. The installed plugin could not be read ({error}).",
                if enabled { "Enable" } else { "Disable" }
            );
        }
    };
    if !enabled {
        let kept = if matches!(target, PluginInstallEnablement::Install)
            && !plugin.enabled_topics.is_empty()
        {
            " Topics that enable it themselves keep it."
        } else {
            ""
        };
        let mut lines = vec![format!(
            "Disable plugin {} for {scope}: its tools, steps and hooks stop serving there.{kept}",
            plugin.name
        )];
        describe_controls(
            state,
            target,
            session_id,
            &mut lines,
            controls_of(&mut plugin),
            Prospect::Switch {
                plugin: name,
                topic_id: topic_of(target),
                enabled,
            },
        )
        .await;
        return lines.join("\n");
    }
    let Some(profile) = &plugin.profile else {
        return format!(
            "Enable plugin {} for {scope}. It has no active revision, so it serves nothing \
             until a package of that name is installed; the choice applies from then.",
            plugin.name
        );
    };
    let mut lines = vec![
        format!(
            "Enable plugin {} {} (revision {}) for {scope}: {}",
            plugin.name, plugin.version, plugin.revision, plugin.description
        ),
        format!("Runs as: {profile}"),
        format!("Grants: {}", list_or_none(plugin.grants.clone())),
        format!(
            "Tools: {}",
            list_or_none(
                plugin
                    .provides
                    .tools
                    .iter()
                    .map(|tool| tool.name.clone())
                    .collect()
            )
        ),
        format!(
            "Hooks: {}",
            list_or_none(
                plugin
                    .provides
                    .hooks
                    .iter()
                    .map(|hook| format!("{} ({})", hook.point, hook.mode))
                    .collect()
            )
        ),
        format!(
            "Places in the turn: {}",
            list_or_none(
                plugin
                    .placements
                    .iter()
                    .map(|placement| placement_line(&placement.placement))
                    .collect()
            )
        ),
    ];
    describe_controls(
        state,
        target,
        session_id,
        &mut lines,
        controls_of(&mut plugin),
        Prospect::Switch {
            plugin: name,
            topic_id: topic_of(target),
            enabled,
        },
    )
    .await;
    if !plugin.secrets.is_empty() {
        lines.push(format!(
            "Secrets it asks for: {}",
            list_or_none(
                plugin
                    .secrets
                    .iter()
                    .map(|secret| secret.name.clone())
                    .collect()
            )
        ));
    }
    lines.join("\n")
}
