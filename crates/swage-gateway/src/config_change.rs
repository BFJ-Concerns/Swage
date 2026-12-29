//! Configuration changes are ordinary granted operations, recorded.
//!
//! There is no separate authoring flow: a mutation surface (an HTTP
//! handler, a gateway tool, an import) validates its input, applies it
//! through the resource's own store, and records one `configuration_change`
//! audit event naming what changed and what it replaced. A handler learns
//! whose change it is serving from [`RouteCaller`], since an agent's granted
//! tool reaches the handler the person's screen does. Recovery is making
//! another change, informed by that record — the audit trail is the
//! history; there is no version store and no undo machinery.
//!
//! The record names each setting the change altered, in the words the
//! settings surface uses, with its value before and after
//! ([`SettingChange`]), beside the whole prior and new state of the named
//! entity. The recorder derives that list from the two states, so a
//! mutation surface supplies only the states and every record is named the
//! same way:
//!
//! - A state is keyed as the settings surface keys the entity. A slice of
//!   the Settings document keeps the document's own paths
//!   (`models.<id>.default_effort`), so one label table serves the whole
//!   document and every slice of it.
//! - The labels are the settings surface's own, chosen by the entity's kind
//!   in [`labels_for`] from the tables `swage_protocol` defines once and
//!   projects to the Settings forms. A kind with no table has each setting
//!   named by its field, in plain words.
//! - A setting the change altered appears in the list only if the two states
//!   differ at it. A change whose value is never recorded, a replaced
//!   credential for one, is shown by a field of the state that differs
//!   without disclosing it.
//!
//! Where the recorder writes the record after the mutation, the two are
//! separate writes, so a crash or storage failure between them can leave an
//! applied change without its record. That window is not silently accepted:
//! a recording failure turns the whole operation into an error naming the
//! applied-but-unrecorded state, so no caller ever reports a recorded change
//! that is not one. A store that can commit the mutation and its record
//! together takes the event from [`config_change_event`] before the write
//! instead, and a recording failure then rolls the change back.

use uuid::Uuid;

use swage_core::{GatewayError, ToolError};
use swage_protocol::client::settings_labels::{FIELD_NAMES, SETTINGS_DOCUMENT, SettingLabels};
use swage_protocol::hosting::SettingChange;
use swage_tool::context::ToolContext;

use crate::state::AppState;

/// Audit attribution supplied by the surface calling a configuration service.
#[derive(Clone, Copy)]
pub struct ConfigChangeCaller<'a> {
    source: &'a str,
    session_id: Option<Uuid>,
    /// Where to ask about a change made through an agent's route.
    pub(crate) agent: Option<&'a AgentCaller>,
    /// What in the session made the change.
    asker: Option<crate::work_behind::Asker>,
}

impl<'a> ConfigChangeCaller<'a> {
    pub const OPERATOR_HTTP: Self = Self {
        source: "operator_http",
        session_id: None,
        agent: None,
        asker: None,
    };

    /// The gateway removing a login kept only until now.
    pub const LOGIN_ENDED: Self = Self {
        source: "login_ended",
        asker: None,
        session_id: None,
        agent: None,
    };

    /// The gateway following a provider's model listing.
    pub const MODEL_LISTING: Self = Self {
        source: "model_listing",
        session_id: None,
        agent: None,
        asker: None,
    };

    /// Swage putting back what an agent changed and the person did not keep.
    pub const NOT_KEPT: Self = Self {
        source: "not_kept",
        session_id: None,
        agent: None,
        asker: None,
    };

    /// The gateway keeping what a check of a model on its provider found.
    pub const MODEL_CHECK: Self = Self {
        source: "model_check",
        session_id: None,
        agent: None,
        asker: None,
    };

    /// A person's message making another model the conversation's own,
    /// which carries what the conversation keeps for its model with it.
    pub const MODEL_CHOICE: Self = Self {
        source: "model_choice",
        session_id: None,
        agent: None,
        asker: None,
    };

    /// Use the dispatched tool's name and the session from its execution context.
    pub fn from_tool(name: &'a str, context: &dyn ToolContext) -> Result<Self, ToolError> {
        Ok(Self {
            source: name,
            session_id: Some(calling_session(name, context)?),
            agent: None,
            asker: crate::work_behind::Asker::of_tool(context),
        })
    }

    pub(crate) fn audit_fields(&self) -> (&'a str, Option<Uuid>) {
        (self.source, self.session_id)
    }

    /// What an agent that made the change made it in; `None` for a change of
    /// the person's or the gateway's own.
    pub(crate) fn asked_in(&self) -> Option<crate::work_behind::AskedIn> {
        Some(crate::work_behind::AskedIn {
            session_id: self.session_id?,
            asker: self.asker,
        })
    }

    /// Who a store that changes a secret or a grant is told made the change.
    pub(crate) fn secret_change_maker(&self) -> swage_storage::model::SecretChangeMaker<'a> {
        swage_storage::model::SecretChangeMaker {
            source: self.source,
            session_id: self.session_id,
            by_agent: self.made_by_an_agent(),
        }
    }

    /// Whether an agent made the change: only an agent's tool makes one
    /// inside a conversation, and only such a change carries its session.
    pub(crate) fn made_by_an_agent(&self) -> bool {
        self.session_id.is_some()
    }
}

/// A [`ConfigChangeCaller`] kept past the borrow it was made from, as by a
/// service made to act for it ([`crate::secret::SecretManager::made_for`]).
#[derive(Debug, Clone)]
pub(crate) struct HeldConfigChangeCaller {
    source: std::sync::Arc<str>,
    session_id: Option<Uuid>,
    asker: Option<crate::work_behind::Asker>,
}

impl HeldConfigChangeCaller {
    pub(crate) fn caller(&self) -> ConfigChangeCaller<'_> {
        ConfigChangeCaller {
            source: &self.source,
            session_id: self.session_id,
            agent: None,
            asker: self.asker,
        }
    }
}

impl From<ConfigChangeCaller<'_>> for HeldConfigChangeCaller {
    fn from(caller: ConfigChangeCaller<'_>) -> Self {
        Self {
            source: caller.source.into(),
            session_id: caller.session_id,
            asker: caller.asker,
        }
    }
}

/// The session a dispatched tool's call was made in.
fn calling_session(name: &str, context: &dyn ToolContext) -> Result<Uuid, ToolError> {
    context.session_id().parse().map_err(|_| {
        ToolError::ExecutionFailed {
            name: name.to_owned(),
            message: "The calling session has no valid ID.".into(),
        }
        .before_execution()
    })
}

/// The agent whose granted tool made the request a route is serving
/// ([`crate::tool::resource`]). The tool puts it on the request it makes
/// inside the process; nothing arriving from the network can carry one.
#[derive(Debug, Clone)]
pub struct AgentCaller {
    /// The tool the agent called, which is its resource's kind.
    pub tool: &'static str,
    /// The session the call was made in.
    pub session_id: Uuid,
    /// The agent that made the call, which a record naming its author by
    /// agent, as a surface's does, names.
    pub agent_id: std::sync::Arc<str>,
    /// The turn the call was made in, where it was made in one.
    pub turn_id: Option<Uuid>,
    /// What that turn may use, for work the call hands on.
    pub(crate) access: Option<std::sync::Arc<crate::turn::TurnAccess>>,
    /// The reply control the call was made in, by its invocation, where it
    /// was made in one.
    pub reply_control: Option<Uuid>,
}

impl AgentCaller {
    /// The agent calling `tool`, from the call's execution context.
    pub fn from_tool(tool: &'static str, context: &dyn ToolContext) -> Result<Self, ToolError> {
        let gateway = context
            .as_any()
            .downcast_ref::<crate::tool_executor::GatewayToolContext>();
        Ok(Self {
            tool,
            session_id: calling_session(tool, context)?,
            agent_id: context.agent_id().into(),
            turn_id: context.turn_id(),
            access: gateway.and_then(|gateway| gateway.access().cloned()),
            reply_control: match crate::work_behind::Asker::of_tool(context) {
                Some(crate::work_behind::Asker::ReplyControl(invocation)) => Some(invocation),
                _ => None,
            },
        })
    }

    /// The limits to keep with work this agent hands on. An agent whose call
    /// says nothing of what it may use hands on what every run has.
    pub(crate) async fn limits(&self) -> crate::turn::Limits {
        match &self.access {
            Some(access) => access.hand_on().await,
            None => crate::turn::Limits::of(Default::default()),
        }
    }

    /// How freely the calling turn may run by the limits its work came with,
    /// where it came with any.
    pub(crate) fn came_with(&self) -> Option<swage_protocol::client::permission::PermissionChoice> {
        self.access.as_ref().and_then(|access| access.came_with())
    }

    /// What in the session made the call.
    pub(crate) fn asker(&self) -> Option<crate::work_behind::Asker> {
        use crate::work_behind::Asker;
        self.reply_control
            .map(Asker::ReplyControl)
            .or(self.turn_id.map(Asker::Turn))
    }

    /// This agent, as the audit record of what it does names it.
    pub(crate) fn acting(&self) -> swage_storage::ActingAgent {
        swage_storage::ActingAgent {
            agent_id: self.agent_id.to_string(),
            session_id: self.session_id,
            turn_id: self.turn_id,
        }
    }
}

/// Who a route is serving: the person at a client, or an agent through a
/// granted tool. A handler whose change is recorded takes this beside its
/// other extractors and hands the record what it says, so the one handler
/// records a person's change and an agent's alike, each as its own:
///
/// ```rust,ignore
/// pub async fn update_topic(
///     State(state): State<AppState>,
///     caller: RouteCaller,
///     Path(id): Path<Uuid>,
///     Json(request): Json<UpdateTopicRequest>,
/// ) -> Result<Json<TopicResponse>, ApiError> {
///     let topic = service::topic::update_topic(&state, id, request, caller.config_change()).await?;
///     Ok(Json(topic))
/// }
/// ```
///
/// A route that must answer an agent differently from a person, as a
/// question the agent's own work raised must, decides that from the caller
/// here, in the handler both reach, and never in the tool.
#[derive(Debug, Clone, Default)]
pub struct RouteCaller(Option<AgentCaller>);

impl RouteCaller {
    /// The person at a client, which every caller is that names no agent.
    pub const PERSON: Self = Self(None);

    /// The attribution a configuration service records the change under.
    pub fn config_change(&self) -> ConfigChangeCaller<'_> {
        let (source, session_id) = self.audit_fields();
        ConfigChangeCaller {
            source,
            session_id,
            agent: self.agent(),
            asker: self.agent().and_then(AgentCaller::asker),
        }
    }

    pub(crate) fn audit_fields(&self) -> (&'static str, Option<Uuid>) {
        match &self.0 {
            Some(agent) => (agent.tool, Some(agent.session_id)),
            None => ConfigChangeCaller::OPERATOR_HTTP.audit_fields(),
        }
    }

    /// The session that made the change, where an agent did.
    pub fn session_id(&self) -> Option<Uuid> {
        self.0.as_ref().map(|agent| agent.session_id)
    }

    /// The agent the route is serving; `None` for the person at a client.
    pub fn agent(&self) -> Option<&AgentCaller> {
        self.0.as_ref()
    }

    /// The limits to keep with work the caller hands on: none from the
    /// person.
    pub(crate) async fn limits(&self) -> crate::turn::Limits {
        match self.agent() {
            Some(agent) => agent.limits().await,
            None => crate::turn::Limits::NONE,
        }
    }

    /// The agent the route is serving, as an audit record names it.
    pub(crate) fn acting(&self) -> Option<swage_storage::ActingAgent> {
        self.agent().map(AgentCaller::acting)
    }

    /// Who a record that names its author by agent says made the change:
    /// the calling agent, or `user` for the person at a client.
    pub fn author(&self) -> &str {
        self.0.as_ref().map_or("user", |agent| &agent.agent_id)
    }

    /// Whether the route is serving an agent calling from `session_id`
    /// itself, which a route that would end or remove a session refuses:
    /// a turn cannot outlive the session it runs in.
    pub fn is_session(&self, session_id: Uuid) -> bool {
        self.session_id() == Some(session_id)
    }
}

impl From<AgentCaller> for RouteCaller {
    fn from(agent: AgentCaller) -> Self {
        Self(Some(agent))
    }
}

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for RouteCaller {
    type Rejection = std::convert::Infallible;

    fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        std::future::ready(Ok(Self(parts.extensions.get::<AgentCaller>().cloned())))
    }
}

/// One configuration change, ready to record.
///
/// `entity_kind`/`entity_id` name the resource at registry grain — for a
/// domain an agent configures through a granted tool, the kind registered in
/// `swage_tool::configuration`, which is also that tool's name;
/// `action` is the operation performed (`create_schedule`,
/// `upsert_agent_definition`, …); `source` names the surface the change
/// came from (a tool name, `operator_http`) and `session_id` ties it to
/// the conversation that authored it, when one did. `prior_state` and
/// `new_state` are whole-entity snapshots — `None` where the entity did
/// not exist on that side of the change.
pub struct ConfigChange<'a> {
    pub entity_kind: &'a str,
    pub entity_id: &'a str,
    pub action: &'a str,
    pub source: &'a str,
    pub session_id: Option<Uuid>,
    pub summary: &'a str,
    pub prior_state: Option<serde_json::Value>,
    pub new_state: Option<serde_json::Value>,
}

/// Record an applied configuration change to the audit trail.
///
/// Call this after the store write succeeds, with the snapshots read
/// around it. The event is part of the change, not a courtesy: a change
/// that cannot be recorded is surfaced as the error it is, and the caller
/// must propagate it rather than report success.
pub async fn record_config_change(
    state: &AppState,
    change: ConfigChange<'_>,
) -> Result<(), GatewayError> {
    record_config_change_in(state.storage.as_ref(), change).await
}

/// What a change was made to, as [`record_callers_change`] records it.
pub(crate) struct Changed<'a> {
    pub entity_kind: &'a str,
    pub entity_id: Uuid,
    /// The conversation it is, or belongs to, which the record is found
    /// from. `None` for what belongs to none.
    pub conversation: Option<Uuid>,
}

/// Record a change `caller` made to a thing that may outlast every
/// conversation, or that ends with the change: the record is filed under no
/// session, so deleting one never takes it, and names the agent, its
/// session and its turn where an agent made the change.
///
/// `summary` says what was done; `prior_state` and `new_state` are as
/// [`ConfigChange`] has them.
pub(crate) async fn record_callers_change(
    state: &AppState,
    caller: &RouteCaller,
    changed: Changed<'_>,
    action: &str,
    summary: &str,
    prior_state: Option<serde_json::Value>,
    new_state: Option<serde_json::Value>,
) -> Result<(), GatewayError> {
    let mut event = config_change_event(ConfigChange {
        entity_kind: changed.entity_kind,
        entity_id: &changed.entity_id.to_string(),
        action,
        source: caller.config_change().source,
        session_id: None,
        summary,
        prior_state,
        new_state,
    });
    if let Some(agent) = caller.acting() {
        agent.name_in(&mut event.metadata);
    }
    if let Some(session_id) = changed.conversation {
        swage_storage::name_acted_on(session_id, &mut event.metadata);
    }
    write_change(state.storage.as_ref(), event).await
}

/// [`record_config_change`], for a service that holds the store rather than
/// the gateway's state.
pub async fn record_config_change_in(
    storage: &dyn swage_storage::store::Storage,
    change: ConfigChange<'_>,
) -> Result<(), GatewayError> {
    write_change(storage, config_change_event(change)).await
}

/// Write the record of a change already made.
pub(crate) async fn write_change(
    storage: &dyn swage_storage::store::Storage,
    event: swage_storage::NewAuditEvent,
) -> Result<(), GatewayError> {
    let summary = event.summary.clone();
    storage
        .create_audit_event(event)
        .await
        .map(|_| ())
        .map_err(|error| {
            GatewayError::ConfigError(format!(
                "'{summary}' was applied but recording it failed ({error}); \
                 the configuration is changed without a record — reconcile before further changes"
            ))
        })
}

/// The words the settings surface uses for the settings of one resource
/// kind. A kind whose surface has labels of its own is added here with its
/// table.
fn labels_for(entity_kind: &str) -> &'static SettingLabels {
    // The whole Settings document, and a provider's slice of it.
    if entity_kind == crate::settings::SETTINGS_DOCUMENT_KIND
        || entity_kind == swage_tool::configuration::MODEL_PROVIDER.kind()
    {
        &SETTINGS_DOCUMENT
    } else if entity_kind == swage_tool::configuration::SECURITY_SETTINGS.kind() {
        &swage_protocol::client::settings_labels::SECURITY_SETTINGS
    } else if entity_kind == swage_tool::configuration::TOPIC.kind() {
        &swage_protocol::client::settings_labels::TOPIC_SETTINGS
    } else {
        &FIELD_NAMES
    }
}

/// The settings at which two states of one entity differ, in key order.
///
/// A table compares field by field, against another table or against
/// nothing, so a created or removed entity lists each setting it carries. A
/// list or a single value is one setting and is reported whole. A side that
/// lacks the setting reports null, as a setting held unset does.
fn setting_changes(
    labels: &SettingLabels,
    prior: Option<&serde_json::Value>,
    new: Option<&serde_json::Value>,
) -> Vec<SettingChange> {
    use serde_json::Value;

    fn collect(
        labels: &SettingLabels,
        prior: &Value,
        new: &Value,
        path: &mut Vec<String>,
        changes: &mut Vec<SettingChange>,
    ) {
        if prior == new {
            return;
        }
        let fields = match (prior, new) {
            (Value::Object(prior), Value::Object(new)) => Some((Some(prior), Some(new))),
            (Value::Object(prior), Value::Null) => Some((Some(prior), None)),
            (Value::Null, Value::Object(new)) => Some((None, Some(new))),
            _ => None,
        };
        let keys: std::collections::BTreeSet<&String> = fields
            .iter()
            .flat_map(|(prior, new)| prior.iter().chain(new.iter()))
            .flat_map(|fields| fields.keys())
            .collect();
        if let Some((prior, new)) = fields
            && !keys.is_empty()
        {
            fn field<'a>(
                fields: Option<&'a serde_json::Map<String, Value>>,
                key: &str,
            ) -> &'a Value {
                fields
                    .and_then(|fields| fields.get(key))
                    .unwrap_or(&Value::Null)
            }
            for key in keys {
                // The snapshots retain resource timestamps for context.
                if path.is_empty() && matches!(key.as_str(), "created_at" | "updated_at") {
                    continue;
                }
                path.push(key.clone());
                collect(labels, field(prior, key), field(new, key), path, changes);
                path.pop();
            }
            return;
        }
        changes.push(SettingChange {
            path: path.clone(),
            label: labels.label(path),
            prior: prior.clone(),
            new: new.clone(),
        });
    }

    let mut changes = Vec::new();
    collect(
        labels,
        prior.unwrap_or(&Value::Null),
        new.unwrap_or(&Value::Null),
        &mut Vec::new(),
        &mut changes,
    );
    changes
}

// Security snapshots keep the effective reading for reconciling files. The
// change list uses the scope's authored values and adds effective movement
// only for settings whose authored value stayed the same.
fn security_change_states(
    prior: &serde_json::Value,
    new: &serde_json::Value,
) -> (serde_json::Value, serde_json::Value) {
    use serde_json::json;

    let mut before = json!({"overrides": {}, "effective": {}});
    let mut after = before.clone();
    let install = new["scope"]["kind"] == "install";
    let settings: std::collections::BTreeSet<&String> = [prior, new]
        .into_iter()
        .filter_map(|state| state["effective"].as_object())
        .flat_map(|effective| effective.keys())
        // Whether questions are skipped is set apart from the rest, below.
        .filter(|key| *key != "questions_skipped")
        .collect();
    for key in settings {
        let section = if prior["overrides"][key] != new["overrides"][key] {
            "overrides"
        } else if install {
            "effective"
        } else {
            continue;
        };
        before[section][key] = prior[section][key].clone();
        after[section][key] = new[section][key].clone();
    }
    before["approval_bundles"] = prior["approval_bundles"].clone();
    after["approval_bundles"] = new["approval_bundles"].clone();
    if prior["skip_questions"] != new["skip_questions"] {
        before["skip_questions"] = prior["skip_questions"].clone();
        after["skip_questions"] = new["skip_questions"].clone();
    } else if install {
        before["effective"]["questions_skipped"] = prior["effective"]["questions_skipped"].clone();
        after["effective"]["questions_skipped"] = new["effective"]["questions_skipped"].clone();
    }
    (before, after)
}

pub(crate) fn config_change_event(change: ConfigChange<'_>) -> swage_storage::NewAuditEvent {
    let labels = labels_for(change.entity_kind);
    let changes = if change.entity_kind == swage_tool::configuration::SECURITY_SETTINGS.kind()
        && let (Some(prior), Some(new)) = (&change.prior_state, &change.new_state)
    {
        let (before, after) = security_change_states(prior, new);
        setting_changes(labels, Some(&before), Some(&after))
    } else {
        setting_changes(
            labels,
            change.prior_state.as_ref(),
            change.new_state.as_ref(),
        )
    };
    swage_storage::NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        session_id: change.session_id,
        entity_kind: change.entity_kind.to_owned(),
        entity_id: change.entity_id.to_owned(),
        event_kind: "configuration_change".to_owned(),
        summary: change.summary.to_owned(),
        metadata: serde_json::json!({
            "action": change.action,
            "source": change.source,
            "changes": changes,
            "prior_state": change.prior_state,
            "new_state": change.new_state,
        }),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn recorded(
        entity_kind: &str,
        prior: serde_json::Value,
        new: serde_json::Value,
    ) -> serde_json::Value {
        config_change_event(ConfigChange {
            entity_kind,
            entity_id: "local",
            action: "set_model_default_effort",
            source: "model_provider",
            session_id: None,
            summary: "Default effort of model local:fast set to high",
            prior_state: Some(prior),
            new_state: Some(new),
        })
        .metadata
    }

    /// The pattern every configuration record follows, shown on one setting:
    /// the surface hands over the entity's two states, and the record names
    /// the setting that differs as Settings labels it.
    #[test]
    fn a_record_names_the_changed_setting_in_the_settings_surfaces_words() {
        let provider = |effort: serde_json::Value| {
            json!({
                "default_model": "local:fast",
                "models": {
                    "local:fast": {"model_id": "fast-wire", "default_effort": effort},
                    "local:deep": {"model_id": "deep-wire", "default_effort": "high"},
                },
            })
        };

        let metadata = recorded(
            swage_tool::configuration::MODEL_PROVIDER.kind(),
            provider(json!(null)),
            provider(json!("high")),
        );

        assert_eq!(
            metadata["changes"],
            json!([{
                "path": ["models", "local:fast", "default_effort"],
                "label": "Models › local:fast › Default effort",
                "prior": null,
                "new": "high",
            }])
        );
    }

    /// A change to any security setting is in the record, under the name
    /// Settings gives it.
    #[test]
    fn no_security_setting_changes_without_the_record_saying_so() {
        use swage_protocol::client::security_settings::EffectiveSecurityChecks;

        let settings = json!(EffectiveSecurityChecks {
            sandbox_enabled: true,
            sandbox_network: Default::default(),
            require_approval: Vec::new(),
            access_gate: Default::default(),
            permission_preset: Default::default(),
            waits_for_yes: Vec::new(),
            ask_before_changes: false,
            questions_skipped: false,
            local_sockets: Vec::new(),
            egress_hosts: Vec::new(),
            browser_hosts: Vec::new(),
            environment_passthrough: Vec::new(),
        });
        let state = |setting: &str, value: &str| json!({ "scope": { "kind": "install" }, "effective": { setting: value } });
        for setting in settings.as_object().unwrap().keys() {
            let metadata = recorded(
                swage_tool::configuration::SECURITY_SETTINGS.kind(),
                state(setting, "before"),
                state(setting, "after"),
            );
            let changes = metadata["changes"].as_array().unwrap();
            assert_eq!(changes.len(), 1, "{setting}: {metadata}");
            assert_eq!(changes[0]["prior"], "before", "{setting}");
            assert_eq!(changes[0]["new"], "after", "{setting}");
            let label = changes[0]["label"].as_str().unwrap();
            assert!(!label.contains(setting.as_str()), "{setting}: {label}");
        }
    }

    /// The rows a save of the Settings document records for two states.
    fn document_rows(
        prior: serde_json::Value,
        new: serde_json::Value,
    ) -> Vec<(String, serde_json::Value, serde_json::Value)> {
        setting_changes(&SETTINGS_DOCUMENT, Some(&prior), Some(&new))
            .into_iter()
            .map(|change| (change.label, change.prior, change.new))
            .collect()
    }

    fn row(
        label: &str,
        prior: serde_json::Value,
        new: serde_json::Value,
    ) -> (String, serde_json::Value, serde_json::Value) {
        (label.to_owned(), prior, new)
    }

    #[test]
    fn a_created_or_removed_entity_lists_each_setting_it_carries() {
        let entity =
            json!({"memory": {"curator_idle_minutes": 10}, "sessions": {"archive_after_days": 7}});

        assert_eq!(
            document_rows(json!(null), entity.clone()),
            [
                row("Memory curation", json!(null), json!(10)),
                row("Session archiving", json!(null), json!(7)),
            ]
        );
        assert_eq!(
            document_rows(entity, json!(null)),
            [
                row("Memory curation", json!(10), json!(null)),
                row("Session archiving", json!(7), json!(null)),
            ]
        );
    }

    #[test]
    fn a_list_is_one_setting_and_an_unchanged_neighbour_is_left_out() {
        assert_eq!(
            document_rows(
                json!({"tools": {"allow": ["file_read"], "deny": ["shell"]}}),
                json!({"tools": {"allow": ["file_read", "file_write"], "deny": ["shell"]}}),
            ),
            [row(
                "Tool allow rules",
                json!(["file_read"]),
                json!(["file_read", "file_write"])
            )]
        );
    }

    #[test]
    fn a_setting_unset_on_both_sides_is_not_a_change() {
        let provider = json!({"providers": {"google": {
            "api_key_env": null, "base_url": null, "has_credential": false, "protocol": "google",
        }}});

        assert_eq!(
            document_rows(json!(null), provider),
            [
                row("Providers › google › Credential", json!(null), json!(false)),
                row(
                    "Providers › google › Protocol",
                    json!(null),
                    json!("google")
                ),
            ]
        );
        assert_eq!(
            document_rows(
                json!({"voice": {"speech_model": "tts-1"}}),
                json!({"voice": {"speech_model": null}}),
            ),
            [row("Speech model", json!("tts-1"), json!(null))]
        );
    }

    #[test]
    fn a_redacted_value_is_named_as_its_state_records_it() {
        assert_eq!(
            document_rows(
                json!({"providers": {"google": {"api_key": "[REDACTED]", "api_key_env": "OLD_KEY", "has_credential": false}}}),
                json!({"providers": {"google": {"api_key": "", "api_key_env": "NEW_KEY", "has_credential": true}}}),
            ),
            [
                row(
                    "Providers › google › API key",
                    json!("[REDACTED]"),
                    json!("")
                ),
                row(
                    "Providers › google › API key environment variable",
                    json!("OLD_KEY"),
                    json!("NEW_KEY")
                ),
                row("Providers › google › Credential", json!(false), json!(true)),
            ]
        );
    }

    #[test]
    fn states_that_differ_only_in_key_order_name_no_setting() {
        let prior: serde_json::Value = serde_json::from_str(
            r#"{"voice": {"speech_model": null, "transcription_model": "whisper-1"}, "tools": {"allow": ["file_read"]}}"#,
        )
        .unwrap();
        let new: serde_json::Value = serde_json::from_str(
            r#"{"tools": {"allow": ["file_read"]}, "voice": {"transcription_model": "whisper-1", "speech_model": null}}"#,
        )
        .unwrap();

        assert!(document_rows(prior, new).is_empty());
    }

    #[test]
    fn a_kind_without_its_own_labels_names_each_setting_by_its_field() {
        let metadata = recorded(
            "workspace_attachment",
            json!({"name": "Field notes", "tags": ["birds"]}),
            json!({"name": "Riverside notes", "tags": ["birds"]}),
        );

        assert_eq!(
            metadata["changes"],
            json!([{
                "path": ["name"],
                "label": "Name",
                "prior": "Field notes",
                "new": "Riverside notes",
            }])
        );
    }
}
