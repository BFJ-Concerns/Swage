//! What the model reads of `agent_definition`: its description and
//! parameters, as the grants its caller holds project them.
//!
//! The tool does two jobs that are allowed apart. Making, changing and
//! deleting definitions is the `agent_definition` grant's, which also lists
//! agents and chooses the starting agent for this session's topic and the
//! installation. Listing and choosing for any topic is the `topic` grant's,
//! which gives no leave to change a definition. [`Offered`] says which of the
//! two a caller holds. Nothing is said to a model of an action or an
//! argument it was not offered, and what is said of another tool is a
//! stretch of [`ABOUT_OTHER_TOOLS`], which goes where that tool is not
//! listed.

use serde_json::{Map, Value, json};
use swage_protocol::client::settings_labels::SETTINGS_DOCUMENT;
use swage_tool::tool::AboutOtherTools;

use super::{ACTIONS, SCOPES};

/// How much of the tool an agent is offered. At least one is true.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Offered {
    /// Making, changing and deleting definitions, with listing and choosing
    /// the starting agent for this session's topic and the installation:
    /// what the `agent_definition` grant gives.
    pub(super) definitions: bool,
    /// Listing and choosing the starting agent for any topic and the
    /// installation: what the `topic` grant gives.
    pub(super) any_topic: bool,
}

impl Offered {
    /// What the `agent_definition` grant gives by itself.
    pub(super) const DEFINITIONS: Self = Self {
        definitions: true,
        any_topic: false,
    };
}

/// The actions that list agents and choose the starting agent, which every
/// offer has.
const CHOICE_ACTIONS: &[&str] = &["list", "set_default", "clear_default"];

const ABOUT_SCHEDULE: &str = ", or can be made anew for another agent with `schedule`";
const ABOUT_MODEL_PROVIDER: &str = ", which is `model_provider`'s";

/// The stretches of the description that are only about other tools.
pub(super) const ABOUT_OTHER_TOOLS: &[AboutOtherTools] = &[
    AboutOtherTools {
        tools: &["schedule"],
        text: ABOUT_SCHEDULE,
    },
    AboutOtherTools {
        tools: &["model_provider"],
        text: ABOUT_MODEL_PROVIDER,
    },
];

/// What the tool is and when it applies.
fn opening(offered: Offered) -> String {
    if !offered.definitions {
        return "List the agents a conversation can start as, and choose which one new \
            conversations start with, in any topic or the whole installation. Each is a named \
            agent a person can choose when starting a session, with its own instructions, \
            model, tool limits and skills. Use it when the person asks which agents there are, \
            or wants new conversations to open with another. No agent is made, changed or \
            deleted here. `action` says which of these the call does:"
            .to_owned();
    }
    let reach = if offered.any_topic {
        "any topic"
    } else {
        "this topic"
    };
    format!(
        "Create, update, delete or list agent definitions, and choose which agent new \
         conversations start with. A definition is a named agent a person can choose when \
         starting a session, with its own instructions, model, tool limits, skills and \
         form of reply. Use it when the person wants an agent made, changed or removed for \
         later sessions, asks which agents exist, or wants new conversations, in {reach} or \
         the whole installation, to open with another. Nothing here changes the session you \
         are in, unless it runs under the definition changed, which then applies from its \
         next turn. `action` says which of these the call does:"
    )
}

/// The lines of the actions that make, change and delete a definition.
fn definition_actions() -> String {
    format!(
        "- `create` needs `id`, `display_name`, `description` and `instructions`. It also \
         takes `model_id`, `light_work`, `tool_permissions`, `skills`, `output_schema` and \
         `output_max_retries`.\n\
         - `update` changes the fields it is given, and null clears an optional one. A \
         text replaces the whole of the stored one, so `list` first to change part of it.\n\
         - `delete` is permanent. A session running under the agent falls back to the \
         configuration's defaults, or, where a topic's definition is deleted, to a global \
         one with the same id. Its schedules stay but no longer run, and are returned in \
         `schedules_that_no_longer_run`: tell the person which. Each runs again once the \
         agent is created again where it was{ABOUT_SCHEDULE}.\n"
    )
}

/// The lines of the actions every offer has.
const CHOICE_ACTION_LINES: &str = "- `list` gives the agents of one place, shipped ones \
     included: this session's topic unless the call names another place. `selectable` marks \
     one a session there can start as, `is_default` the one new conversations there start \
     with, and `default_agent` is the choice made for that place itself, absent where it has \
     made none.\n\
     - `set_default` makes the agent `id` the one new conversations start with in one place. \
     `clear_default` removes that place's choice instead, so that a topic follows the \
     installation's again and the installation starts with the built-in assistant. Both act \
     on the whole installation unless the call names a topic. Conversations already started \
     keep their agent. Anywhere starts with the built-in assistant while the agent chosen is \
     deleted or cannot be selected.";

/// How a call names the place it acts on.
fn places(offered: Offered) -> String {
    let rest = if offered.definitions {
        "every other action"
    } else {
        "`set_default` and `clear_default`"
    };
    let meant = if offered.definitions {
        "change"
    } else {
        "choice"
    };
    let mut text = format!(
        "`scope` names the place: `global`, the whole installation, or `topic`, this \
         session's topic alone. Left out, it is `topic` for `list` and `global` for {rest}, so \
         a {meant} meant for this topic alone needs `scope` `topic`."
    );
    match (offered.definitions, offered.any_topic) {
        (true, true) => text.push_str(
            " For `list`, `set_default` and `clear_default`, the argument `topic` names any \
             other topic instead, by its name or id; a definition is created, updated or \
             deleted only globally or in this session's topic.",
        ),
        (false, _) => {
            text.push_str(" The argument `topic` names any other topic instead, by its name or id.")
        }
        (true, false) => {}
    }
    text.push_str(
        " Conversations in no topic are in General, which has its own choice like any topic.",
    );
    if offered.definitions {
        text.push_str(
            " The built-in assistant and the memory curator cannot be changed or deleted.",
        );
    }
    text
}

/// What a definition does and does not settle about the agent it names.
fn what_a_definition_settles() -> String {
    format!(
        "A definition only narrows the tools the configuration grants. Which tools wait \
         for the person's yes is not set here, and an agent can ask for a tool it does not \
         start with unless it is denied. `tools_without_effect` in a result names the \
         allowed tools that give the agent nothing as the installation stands, and the \
         note beside it says why, where that is changed and what to tell the person. How \
         much an agent reasons goes by its model's default effort{ABOUT_MODEL_PROVIDER}."
    )
}

/// The tool's description for an agent offered `offered` of it.
pub(super) fn description(offered: Offered) -> String {
    let mut text = opening(offered);
    text.push_str("\n\n");
    if offered.definitions {
        text.push_str(&definition_actions());
    }
    text.push_str(CHOICE_ACTION_LINES);
    text.push_str("\n\n");
    text.push_str(&places(offered));
    if offered.definitions {
        text.push_str("\n\n");
        text.push_str(&what_a_definition_settles());
    }
    text
}

fn action(offered: Offered) -> Value {
    if offered.definitions {
        json!({
            "type": "string",
            "enum": ACTIONS,
            "description": "What the call does, as the tool's description sets out: \
                `create`, `update` or `delete` a definition, `list` the agents of a place, or \
                `set_default` or `clear_default` for its starting agent. `create` is refused \
                where the definition exists at that scope, and `update` where it does not."
        })
    } else {
        json!({
            "type": "string",
            "enum": CHOICE_ACTIONS,
            "description": "What the call does, as the tool's description sets out: `list` \
                the agents of a place, or `set_default` or `clear_default` for its starting \
                agent."
        })
    }
}

fn id(offered: Offered) -> Value {
    let description = if offered.definitions {
        "The definition's lasting identifier, in lowercase ASCII letters, digits and \
         hyphens. People know the agent by `display_name`, so find the id of one they name \
         with `list`. Every action but `list` and `clear_default` needs it."
    } else {
        "The agent's lasting identifier, as `list` gives it. People know an agent by \
         `display_name`, so find the id of one they name with `list` for the place the \
         choice is for. `set_default` needs it."
    };
    json!({"type": "string", "description": description})
}

fn scope(offered: Offered) -> Value {
    let mut description = String::from(if offered.definitions {
        "`global` or `topic`: where the definition is, whose agents `list` gives, or whose \
         starting agent is chosen."
    } else {
        "`global` or `topic`: whose agents `list` gives, or whose starting agent is chosen."
    });
    description.push_str(" Left out, it is `topic` for `list` and `global` otherwise.");
    if offered.any_topic {
        description.push_str(" Leave it out where `topic` is given.");
    }
    description.push_str(
        " With `global`, `list` gives only the global agents and the built-in ones. The \
         installation's starting agent is a global agent or the built-in assistant, and a \
         topic's is any agent `list` shows as `selectable` there. A topic's own agent hides a \
         global one with the same id there, including where the topic follows the \
         installation's choice.",
    );
    json!({"type": "string", "enum": SCOPES, "description": description})
}

fn topic() -> Value {
    json!({
        "type": "string",
        "description": "Another topic, for `list`, `set_default` and `clear_default`: its \
            name as the person gives it, or its id. `General` names where \
            conversations in no topic are. A \
            refusal names the topics there are."
    })
}

/// The arguments that say what a definition holds.
fn definition_fields() -> Map<String, Value> {
    let string_array = |description: &str| json!({"type": "array", "items": {"type": "string"}, "description": description});
    let allow_rules = SETTINGS_DOCUMENT.label(&["tools", "allow"]);
    let fields = json!({
        "display_name": {
            "type": "string",
            "description": "The name people see when they choose an agent and in the agent settings."
        },
        "description": {
            "type": "string",
            "description": "One or two sentences on what the agent is for, shown beside its name in the agent settings."
        },
        "instructions": {
            "type": "string",
            "description": "The agent's standing instructions, complete, as it will read them at the start of every session, after the operator's own guidance."
        },
        "model_id": {
            "type": ["string", "null"],
            "description": "The catalogue id of the model its sessions run on, unless the \
                person picks another. Without one, a conversation opened under the agent \
                starts on the default model, and work delegated to it runs on the model of \
                the conversation that delegated. A refusal names the ids there are."
        },
        "light_work": {
            "type": "boolean",
            "description": "True where the work other agents delegate to this one is \
                simple enough for a smaller model. It then runs on the Light work model, \
                where one is chosen and the definition names no `model_id`. A conversation \
                the person opens under the agent is not affected."
        },
        "tool_permissions": {
            "type": ["object", "null"],
            "description": "The tools the agent starts with, and those kept from it throughout. Left out on `create`, it has all that the configuration grants.",
            "properties": {
                "allow": string_array(&format!("The tools it starts with: tool names, bundles defined in `bundles` here, or `*` for all that the configuration grants. A tool counts only where the applicable {allow_rules} reach it too. A bundle from the installation's settings is not read here.")),
                "deny": string_array("Tool names, bundles and patterns kept from it even where allowed. A bundle not defined in `bundles` is the installation's."),
                "bundles": {
                    "type": "object",
                    "additionalProperties": {"type": "array", "items": {"type": "string"}},
                    "description": "Each bundle's name with the tools it stands for. Give an empty object where there are none."
                }
            },
            "required": ["allow", "deny", "bundles"],
            "additionalProperties": false
        },
        "skills": {
            "type": ["array", "null"],
            "items": {"type": "string"},
            "description": "The names of the skills the agent has in use in every session, as the skill catalogue lists them."
        },
        "output_schema": {
            "type": ["object", "null"],
            "description": "A JSON Schema the agent's final reply must satisfy. One that does not is retried. Without it, replies are free-form."
        },
        "output_max_retries": {
            "type": ["integer", "null"],
            "minimum": 0,
            "maximum": u32::MAX,
            "description": "How many times a reply failing `output_schema` is retried before the turn fails, in place of the configured default."
        }
    });
    match fields {
        Value::Object(fields) => fields,
        _ => Map::new(),
    }
}

/// The tool's parameters for an agent offered `offered` of it.
pub(super) fn parameters(offered: Offered) -> Value {
    let mut properties = Map::new();
    properties.insert("action".into(), action(offered));
    properties.insert("id".into(), id(offered));
    properties.insert("scope".into(), scope(offered));
    if offered.any_topic {
        properties.insert("topic".into(), topic());
    }
    let mut actions = vec![
        json!({ "properties": { "action": { "const": "list" } } }),
        json!({ "properties": { "action": { "const": "clear_default" } } }),
        json!({ "properties": { "action": { "const": "set_default" } }, "required": ["id"] }),
    ];
    if offered.definitions {
        properties.extend(definition_fields());
        actions.extend([
            json!({ "properties": { "action": { "const": "delete" } }, "required": ["id"] }),
            json!({
                "properties": {
                    "action": { "const": "create" },
                    "model_id": true, "light_work": true, "tool_permissions": true,
                    "skills": true, "output_schema": true, "output_max_retries": true
                },
                "required": ["id", "display_name", "description", "instructions"]
            }),
            json!({
                "properties": {
                    "action": { "const": "update" },
                    "display_name": true, "description": true, "instructions": true,
                    "model_id": true, "light_work": true, "tool_permissions": true,
                    "skills": true, "output_schema": true, "output_max_retries": true
                },
                "required": ["id"]
            }),
        ]);
    }
    json!({
        "type": "object",
        "properties": properties,
        "oneOf": actions,
        "required": ["action"],
        "additionalProperties": false
    })
}
