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
//!
//! A domain through which an agent acts with the person's authority in a
//! session that is not its own is also listed in [`STAND_INS`], which is
//! what holds it to a grant made by name.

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
/// Conversations: starting, branching, stopping and deleting them, and the
/// material attached to one.
pub const CONVERSATION: ConfigurationResource = resource("conversation");
/// The turns an agent starts in a conversation that is not its own: a
/// message sent to it, or an earlier request of it sent again.
pub const CONVERSATION_TURN: ConfigurationResource = resource("conversation_turn");
/// Servers whose tools the installation can use.
pub const MCP_SERVER: ConfigurationResource = resource("mcp_server");
/// The model providers Settings configures, each with the models it serves.
pub const MODEL_PROVIDER: ConfigurationResource = resource("model_provider");
/// The questions sessions are waiting on the person to answer, as Activity
/// lists and answers them.
pub const PENDING_QUESTION: ConfigurationResource = resource("pending_question");
/// The settings sections installed plugins declare.
pub const PLUGIN_SETTINGS: ConfigurationResource = resource("plugin_settings");
/// The installation's recovery exports, as Settings → Recovery captures
/// and lists them.
pub const RECOVERY_EXPORT: ConfigurationResource = resource("recovery_export");
/// The answers to questions the installation remembers, as Settings →
/// Security lists and forgets them.
pub const REMEMBERED_ANSWER: ConfigurationResource = resource("remembered_answer");
/// Standing schedules.
pub const SCHEDULE: ConfigurationResource = resource("schedule");
/// Surfaces in any session, and the shared library of saved ones.
pub const SURFACE: ConfigurationResource = resource("surface");
/// The governed secrets the gateway resolves by reference.
pub const SECRET: ConfigurationResource = resource("secret");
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
/// Saved workflows as a topic holds them, and the runs Activity shows.
pub const WORKFLOW: ConfigurationResource = resource("workflow");
/// The questions workflow runs are waiting on an answer to, in any topic.
pub const WORKFLOW_QUESTION: ConfigurationResource = resource("workflow_question");

/// Every registered configuration resource.
pub const RESOURCES: &[ConfigurationResource] = &[
    AGENT_DEFINITION,
    CHANNEL,
    CONVERSATION,
    CONVERSATION_TURN,
    MCP_SERVER,
    MODEL_PROVIDER,
    PENDING_QUESTION,
    PLUGIN_SETTINGS,
    RECOVERY_EXPORT,
    REMEMBERED_ANSWER,
    SCHEDULE,
    SECRET,
    SECURITY_SETTINGS,
    SESSION_EFFORT,
    SESSION_VALUES,
    SETTINGS,
    SKILL,
    SURFACE,
    TASK_DEFINITION,
    TOPIC,
    TURN_GRAPH,
    WORKFLOW,
    WORKFLOW_QUESTION,
];

/// The resources through which an agent stands in for the person in a
/// session that is not its own. What the agent does there runs on that
/// session's authority and not on the agent's: a turn it starts has the
/// other conversation's agent and grants, and a question it answers lets
/// through a call the other session's checks held back. A question it
/// answers for a workflow run decides what that run's workers do. No wildcard grants
/// one ([`crate::permission::EXPLICIT_GRANT_TOOLS`]) and no shipped bundle
/// holds one, so an agent has one only where a person named it. What else
/// each is held to, and where, is `swage_gateway::stand_in`'s to say.
pub const STAND_INS: &[ConfigurationResource] =
    &[CONVERSATION_TURN, PENDING_QUESTION, WORKFLOW_QUESTION];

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
