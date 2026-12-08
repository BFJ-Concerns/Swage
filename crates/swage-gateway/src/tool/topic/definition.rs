use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;

pub(super) const DESCRIPTION: &str = "List this installation's topics with their settings, or change one topic's name, \
     description or tags. A topic is shared context a session can be started in: its \
     memory, its attached workspaces and its own configuration. `list` returns every topic \
     with its id, name, description, tags, the model its sessions use by default and, as \
     `slug`, the name of the directory that holds its memory, files and configuration; \
     where a topic's configuration does not load, it gives the reason. `update` changes the \
     fields it is given on one topic; a field left out keeps its value.\n\n\
     It applies when the person asks which topics exist or how one is set up, or asks for \
     a topic to be renamed, described or tagged. A topic's security checks, and the preset \
     its new sessions start under, are read and changed with `security_settings`; the \
     agents a topic can choose from with `agent_definition`.\n\n\
     Renaming a topic changes the name people see and nothing else. Its memory, files and \
     configuration stay in the directory the topic was given when it was created, its \
     workspaces stay attached, and its sessions go on finding them. `slug` therefore stays \
     as it was and can stop resembling the name: take a topic's directory from `slug`, \
     never from its name.\n\n\
     An `update` shows at once wherever the topic is listed, and is written to the audit \
     trail against the calling session, naming each field it changed with the value before \
     and after. This tool does not create or delete a topic, attach a workspace to one, or \
     move a session between topics; the person does those in the web UI.";

pub(super) const IGNORED: &[IgnoredArguments] = &[IgnoredArguments {
    action: "list",
    arguments: &["topic_id", "name", "description", "tags"],
}];

pub(super) fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["list", "update"],
                "description": "Use list alone to read every topic and its settings. Use update to change one topic; it needs `topic_id` and at least one of `name`, `description` and `tags`."
            },
            "topic_id": {
                "type": "string",
                "format": "uuid",
                "description": "For update, the id of the topic as list returns it. People know a topic by its name; list shows each id beside its name."
            },
            "name": {
                "type": "string",
                "minLength": 1,
                "description": "For update, the topic's new name, as people will see it wherever topics are listed. A rename takes any name that is not blank and that no other topic already has; a name of white space alone counts as blank. The topic keeps its directory and everything in it; only the name changes."
            },
            "description": {
                "type": "string",
                "description": "For update, text saying what the topic is for, shown beside its name. It replaces the whole stored description; an empty string clears it."
            },
            "tags": {
                "type": "array",
                "items": { "type": "string" },
                "description": "For update, the topic's labels, which narrow the surface library's catalogue for its sessions. The list replaces the stored one, so include every tag that should remain; an empty list clears them. Tags are stored trimmed and in lower case."
            }
        },
        "required": ["action"],
        "additionalProperties": false,
        "oneOf": [
            { "properties": { "action": { "const": "list" } }, "maxProperties": 1 },
            {
                "properties": { "action": { "const": "update" } },
                "required": ["topic_id"],
                "minProperties": 3
            }
        ]
    })
}
