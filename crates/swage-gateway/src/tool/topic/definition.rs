use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;

pub(super) const DESCRIPTION: &str = "List this installation's topics with their current configuration, or change one \
     topic's name, description or tags. A topic is shared context a session can be started \
     in: its memory, its attached workspaces and its own configuration. `list` returns every \
     topic with its id, name, description, tags, the model its sessions use by default, the \
     folders attached to it as `workspaces`, its security checks as `security` and, as \
     `slug`, the name of the directory that holds its memory, files and configuration. \
     `update` changes the fields it is given on one topic; a field left out keeps its \
     value. It returns the topic without `workspaces` or `security`, which only `list` \
     gives.\n\n\
     It applies when the person asks which topics exist, how one is set up, which folders \
     it works in or what its sessions may do without asking, or asks for a topic to be \
     renamed, described or tagged. `list` only reads the security checks. To change a \
     topic's checks or the preset its new sessions start under, or to read the \
     installation's own settings, which no topic's entry holds, use `security_settings`. \
     The agents a topic can choose from are read and changed with `agent_definition`.\n\n\
     Each entry of `workspaces` is one attached folder. Its `permissions` are `read` and \
     `write` for a folder sessions may change, and `read` alone for one attached to be \
     read. `is_trusted` is false where the person has revoked trust in the folder, and \
     sessions then get no file access to it and none of its instruction files. \
     `is_default` marks the folder a session in the topic works in when none is chosen \
     for it, and `is_missing` a folder whose path was not on disk when the list was made. \
     `security` is what `security_settings` returns when it reads that topic: as \
     `effective`, the checks in force for its sessions; as `overrides`, the settings the \
     topic holds of its own over the installation's; and as `relaxed`, each check \
     standing below its shipped default with the scope that relaxed it.\n\n\
     A topic whose settings could not all be read is still listed, with a reason where \
     the reading failed. `security_error` stands in place of `security` and says why the \
     topic's security checks could not be read. `configuration_error` says why the \
     topic's configuration gave no default model, and the model is then left out. Each \
     explains only its own gap: a topic can carry either, both or neither, and whatever \
     else its entry holds stands as given.\n\n\
     Renaming a topic changes the name people see and nothing else. Its memory, files and \
     configuration stay in the directory the topic was given when it was created, its \
     workspaces stay attached, and its sessions go on finding them. `slug` therefore stays \
     as it was and can stop resembling the name: take a topic's directory from `slug`, \
     never from its name.\n\n\
     An `update` shows at once wherever the topic is listed, and is written to the audit \
     trail against the calling session, naming each field it changed with the value before \
     and after. This tool does not create or delete a topic, attach or detach a workspace, \
     change a workspace's trust, or move a session between topics; the person does those \
     in the web UI.";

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
                "description": "Use list alone to read every topic with its settings, its attached workspaces and its security checks. Use update to change one topic's name, description or tags; it needs `topic_id` and at least one of `name`, `description` and `tags`, and changes nothing else about the topic."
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
