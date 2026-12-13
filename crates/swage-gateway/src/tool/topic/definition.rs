use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;

pub(super) const DESCRIPTION: &str = "List this installation's topics with their current configuration, or change one \
     topic's name, description or tags. A topic is shared context a session can be started \
     in with its own memory, workspaces and configuration. `list` returns the default \
     topic under `general` and the other topics under `topics`, each \
     with its id, name, description and tags; as `effective_default_model`, the model \
     its sessions use by default; as `workspaces`, the folders attached to it; as \
     `security`, its security checks, where you may read them without the person's \
     approval; and, as `slug`, the name of the directory that holds its memory, files and \
     configuration. `update` changes the fields it is given on one topic; a field left out \
     keeps its value. It returns the topic without `workspaces` or `security`, which only \
     `list` gives.\n\n\
     It applies when the person asks which topics exist, how one is set up, which folders \
     it works in or what its sessions may do without asking, or asks for a topic to be \
     renamed, described or tagged. `list` only reads the security checks. To change a \
     topic's checks or the preset its new sessions start under, or to read the \
     installation's own settings, which no topic's entry holds, use `security_settings`. \
     The agents a topic can choose from are read and changed with `agent_definition`.\n\n\
     A topic's security checks belong to `security_settings`, so `list` gives them only \
     where this session would let you read them with that tool without waiting for the \
     person's approval. Where it would not, no entry carries `security` or \
     `security_error`, and the rest of each entry is complete. Their absence says nothing \
     about a topic's checks, so do not tell the person that the topic sets none. If \
     `security_settings` is among your tools, read the topic's checks with it: that call \
     waits for the person's approval where one is needed, which `list` never asks for. If \
     it is not, tell the person the checks are outside what you can read.\n\n\
     Each entry of `workspaces` is one attached folder. Its `permissions` are `read` and \
     `write` for a folder sessions may change, and `read` alone for one attached to be \
     read. `is_trusted` is false where the person has revoked trust in the folder, and \
     sessions then get no file access to it and none of its instruction files. \
     `is_default` marks the folder the topic is set to start a session in when none is \
     chosen for it. It is that setting and not a report of use: a default that is \
     untrusted or missing is passed over. `is_missing` is true for a folder the gateway \
     did not find at its path when the list was made. That covers two cases, which \
     `path_error` tells apart. Without `path_error`, the gateway looked and the path is \
     not on disk. With it, the gateway could not look, for lack of permission on the path \
     or a like failure, and `path_error` gives the reason: the folder may well be there, \
     so report it as one the gateway cannot read, not as gone.\n\n\
     `security` is the reading `security_settings` gives when it reads that topic, with \
     the fields that tool's description names. Its `effective` describes the topic and no \
     one session: the checks the topic's sessions run under, and the preset a new session \
     starts under. A session whose preset has since been switched asks and is confined as \
     its own preset says.\n\n\
     One topic's failed reading never costs the list its other topics. A topic whose \
     settings could not all be read is still listed, with a reason in place of the part \
     that failed. `workspaces_error` stands in place of `workspaces` and says why the \
     topic's attached folders could not be read. `security_error` stands in place of \
     `security` and says why its security checks could not be read. \
     `configuration_error` says why the topic's configuration could not be read for its \
     default model, and `effective_default_model` is then null; null with no \
     `configuration_error` means no default model is configured for the topic. Each \
     explains only its own gap: a topic can carry any of them or none, and whatever else \
     its entry holds stands as given.\n\n\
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
                "description": "Use list alone to read every topic with its settings, its attached workspaces and, where you may read them without the person's approval, its security checks. Use update to change one topic's name, description or tags; it needs `topic_id` and at least one of `name`, `description` and `tags`, and changes nothing else about the topic."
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
