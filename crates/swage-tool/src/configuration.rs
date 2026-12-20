//! Configuration resources: the configurable domains an agent lists and
//! changes through granted tools.
//!
//! Each domain is one registered kind, and the kind's name is used three
//! ways. It is the name of the tool that lists and changes the domain, so
//! it is what a grant names in `allow`, `deny` or `require_approval`, and
//! it is the `entity_kind` of every `configuration_change` record for the
//! domain. A grant therefore scopes by domain, and one name leads from a
//! tool an agent holds to the record of what that tool changed.
//!
//! A new configurable domain is added here first. Registering the kind
//! reserves its name for the built-in tool ([`crate::registry`]). The
//! gateway then makes the tool from the routes the domain's screen calls
//! (`swage_gateway::tool::resource`), so the agent's change is the screen's
//! own, made by the handler the screen reaches and recorded under the kind
//! as the person's is. A domain whose tool was written by hand makes its
//! mutations through a service shared with the settings surface, which
//! records the change under the kind.

/// One configurable domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigurationResource {
    kind: &'static str,
}

impl ConfigurationResource {
    /// The domain's one name: its tool, its grant, and the `entity_kind`
    /// of its `configuration_change` records.
    pub const fn kind(self) -> &'static str {
        self.kind
    }
}

const fn resource(kind: &'static str) -> ConfigurationResource {
    ConfigurationResource { kind }
}

/// The durable agents a person chooses when starting a session.
pub const AGENT_DEFINITION: ConfigurationResource = resource("agent_definition");
/// The chat links that let a messaging account reach an agent.
pub const CHANNEL: ConfigurationResource = resource("channel");
/// The model providers Settings configures, each with the models it serves.
pub const MODEL_PROVIDER: ConfigurationResource = resource("model_provider");
/// The settings sections installed plugins declare.
pub const PLUGIN_SETTINGS: ConfigurationResource = resource("plugin_settings");
/// Standing schedules.
pub const SCHEDULE: ConfigurationResource = resource("schedule");
/// The security checks of the install and of each topic.
pub const SECURITY_SETTINGS: ConfigurationResource = resource("security_settings");
/// The reasoning effort a session's turns ask for.
pub const SESSION_EFFORT: ConfigurationResource = resource("session_effort");
/// The values a session keeps for its own context.
pub const SESSION_VALUES: ConfigurationResource = resource("session_values");
/// The install's Settings document: providers, models and their defaults,
/// generation presets, voice, and the runtime sections Settings saves.
pub const SETTINGS: ConfigurationResource = resource("settings");
/// The skills an agent can load, and which of them are switched on.
pub const SKILL: ConfigurationResource = resource("skill");
/// The contracts a delegated child runs under.
pub const TASK_DEFINITION: ConfigurationResource = resource("task_definition");
/// Topics and each topic's own settings.
pub const TOPIC: ConfigurationResource = resource("topic");
/// The turn graph: which implementation serves each step of a turn.
pub const TURN_GRAPH: ConfigurationResource = resource("turn_graph");

/// Every registered configuration resource.
pub const RESOURCES: &[ConfigurationResource] = &[
    AGENT_DEFINITION,
    CHANNEL,
    MODEL_PROVIDER,
    PLUGIN_SETTINGS,
    SCHEDULE,
    SECURITY_SETTINGS,
    SESSION_EFFORT,
    SESSION_VALUES,
    SETTINGS,
    SKILL,
    TASK_DEFINITION,
    TOPIC,
    TURN_GRAPH,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_is_registered_once() {
        let mut kinds: Vec<_> = RESOURCES.iter().map(|resource| resource.kind()).collect();
        kinds.sort_unstable();
        let registered = kinds.len();
        kinds.dedup();
        assert_eq!(kinds.len(), registered);
    }
}
