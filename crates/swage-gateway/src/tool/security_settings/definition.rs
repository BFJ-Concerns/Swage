use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;

pub(super) const DESCRIPTION: &str = "Read or change the security settings of the installation or a topic, and read the permission preset this session runs under. \
     Installation and topic settings determine whether \
     commands run in the sandbox, whether sandboxed commands reach the network, which \
     granted tools wait for the person's approval, what else an agent has only once the \
     person says yes, the preset new sessions start under, \
     and, for the installation, what is asked of a client on another machine. Each scope \
     holds only the settings it was given: a topic that sets nothing follows the \
     installation, and the installation follows the shipped defaults. `read` returns, for \
     one scope: as `effective`, every setting as it stands there once the scopes beneath \
     have decided what the scope leaves unset; as `overrides`, the scope's own settings; \
     as `relaxed`, each check standing below its shipped default with the scope that \
     relaxed it; and as `available_tools`, the tool names an approval list accepts. `save` \
     changes the settings it is given for one scope: a setting left out keeps its value, \
     and a setting given as null is cleared, so that the scope beneath decides it \
     again.\n\n\
     `effective` describes the scope and no one session: the checks its sessions run \
     under, and as `permission_preset` the preset a new session starts under. A session \
     whose preset has since been switched asks and is confined as its own preset says.\n\n\
     It applies when the person asks what sessions may do without asking, or asks for a \
     check to be relaxed, tightened or restored for a topic or for the whole installation. \
     A topic's checks are read here, one topic at a time; `topic` lists the topics with \
     their ids. With `scope: session`, `read` returns this session's `permission_preset`, and \
     `save` is refused: the preset of a session already open, this one or any other, is changed \
     with `conversation`. Which tools an agent may call is not a check and is not \
     set here: grants are narrowed per agent with `agent_definition`.\n\n\
     An installation or topic `save` is made once the person has said yes to it: the question \
     is put to them as the call is made. It applies to turns \
     that start after it in every session of the scope, this one included, and stays until \
     it is saved again. It is recorded once in the audit trail against the calling session, \
     with the scope's settings before and after, and Settings shows the new state.";

pub(super) const IGNORED: &[IgnoredArguments] = &[IgnoredArguments {
    action: "read",
    arguments: &[
        "sandbox_enabled",
        "sandbox_network",
        "require_approval",
        "access_gate",
        "permission_preset",
        "waits_for_yes",
    ],
}];

pub(super) fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["read", "save"],
                "description": "Use read for one scope's checks as they stand. Use save to change the installation's or a topic's own settings; it needs at least one setting."
            },
            "scope": {
                "type": "string",
                "enum": ["install", "topic", "session"],
                "description": "Whose settings: `install` for the whole installation, which every session starts from, `topic` for one topic, or `session`, for `read` only, for the preset this session runs under."
            },
            "topic_id": {
                "type": "string",
                "format": "uuid",
                "description": "With scope `topic`, the id of the topic as the `topic` tool lists it. Leave it out to use the session's own topic, including General."
            },
            "sandbox_enabled": {
                "type": ["boolean", "null"],
                "description": "For save: whether shell commands, Python and file changes in the scope's turns are confined to the sandbox. False relaxes the check, and they then run unconfined on the gateway's machine."
            },
            "sandbox_network": {
                "type": ["string", "null"],
                "enum": ["open", "none", null],
                "description": "For save: what a sandboxed command reaches on the network. `open`, the shipped default, is the machine's own network; `none` confines it to no network at all, which also stops it fetching packages or pushing to a forge."
            },
            "require_approval": {
                "type": ["array", "null"],
                "items": {
                    "oneOf": [
                        { "type": "string" },
                        {
                            "type": "object",
                            "properties": {
                                "tool": { "type": "string" },
                                "timeout": { "type": ["integer", "null"], "minimum": 0 },
                                "timeout_policy": { "type": ["string", "null"], "enum": ["reject", "interrupt", null] }
                            },
                            "required": ["tool"],
                            "additionalProperties": false
                        }
                    ]
                },
                "description": "For save: the granted tools that wait for the person's approval before each call in the scope's attended sessions. Each entry is a tool name or bundle name from the names read returns, or an entry object exactly as read returned it. The list replaces the scope's stored one, so include every entry that should remain; an empty list asks about no tool. Listing a tool does not grant it."
            },
            "access_gate": {
                "type": ["string", "null"],
                "enum": ["token", "warn", "off", null],
                "description": "For save with scope `install` only: what the gateway does with a request from another machine that carries no pairing token. `token`, the shipped default, refuses it; `warn` admits and logs it; `off` admits it."
            },
            "permission_preset": {
                "type": ["string", "null"],
                "enum": ["workspace", "read_only", "unrestricted", null],
                "description": "For save: the preset a new session in the scope starts under. `workspace`, the shipped default, works inside the session's workspace without asking, sandboxed, and asks at its boundary; `read_only` reads without acting; `unrestricted` asks nothing and runs without the sandbox. Sessions already open keep the preset they have."
            },
            "waits_for_yes": {
                "type": ["array", "null"],
                "items": { "type": "string" },
                "description": "For save: what an agent in the scope has only once the person says yes, each by its name: `administrator`, for administrator rights; `unconfined`, for running something outside the sandbox; `private`, for private keys, stored logins and Swage's own data together; or one thing, such as `login:Bank`, `folder:/srv/diary` or `site:example.org`. The list replaces the scope's stored one, so include every entry that should remain. How freely a session runs and this list itself always wait and are not listed. A tool goes in `require_approval`."
            }
        },
        "required": ["action", "scope"],
        "additionalProperties": false,
        "oneOf": [
            { "properties": { "action": { "const": "read" } }, "maxProperties": 3 },
            {
                "properties": { "action": { "const": "save" } },
                "anyOf": [
                    { "required": ["sandbox_enabled"] },
                    { "required": ["sandbox_network"] },
                    { "required": ["require_approval"] },
                    { "required": ["access_gate"] },
                    { "required": ["permission_preset"] },
                    { "required": ["waits_for_yes"] }
                ]
            }
        ]
    })
}
