use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;

pub(super) const DESCRIPTION: &str = "List the installed plugins, install a plugin package from a \
     directory on the gateway's host, enable or disable an installed plugin for the whole \
     install or one topic, remove one, or grant or revoke a secret a plugin asks for. A plugin runs its own code: it can add tools, steps of the turn and \
     hooks that see messages and tool calls, and these serve in every conversation where the \
     plugin is enabled. So the person may be asked to approve an install, enable or disable \
     before it runs, and each is recorded against this conversation.\n\n\
     `list` returns each plugin's name, version and revision, whether it loads, where it is \
     enabled (`enabled_for_install`, and the topics that enable or disable it on their own), \
     the host grants it asks for, the tools, steps and hooks it provides, and `placements`: \
     where it attaches itself in the turn, each with an `outcome` saying whether it serves \
     (`placed`), is placed by the turn's own configuration instead (`taken_by_revision`), is \
     declined or refused (with the reason), or is `inactive` because the plugin is enabled \
     nowhere or does not load.\n\n\
     `install` reads the package, checks it, installs it and enables it in the same call. A \
     package whose name is already installed becomes that plugin's new revision. `enable` and \
     `disable` change one scope's answer; a topic's own answer overrides the install's for \
     that topic. Each returns the plugin as `list` shows it, after the change.\n\n\
     `remove` removes an installed plugin everywhere and clears its enablement, secret grants \
     and settings; a plugin shipped with Swage cannot be removed, only disabled. A plugin \
     lists under `secrets` each secret it asks for, by name, with the `id` of the stored \
     secret granted to it, if any. `grant_secret` grants one of them a stored secret, which \
     the plugin's code can then read: you may grant only a managed secret owned by \
     \"agent\", one you stored with `secret`; any other is the person's to grant on the \
     Plugins page. `revoke_secret` takes a grant away. Both name the plugin's `revision` as \
     `list` gives it.\n\n\
     It applies when the person asks to install, add, enable, switch on, disable, switch \
     off or remove a plugin, to give a plugin a key it needs or take one away, or asks which \
     plugins are installed or where one attaches. A plugin's own \
     settings are read and saved with `plugin_settings`.";

pub(super) const IGNORED: &[IgnoredArguments] = &[
    IgnoredArguments {
        action: "list",
        arguments: &[
            "source_path",
            "plugin",
            "scope",
            "topic_id",
            "revision",
            "secret_name",
            "secret_id",
        ],
    },
    IgnoredArguments {
        action: "install",
        arguments: &["plugin", "revision", "secret_name", "secret_id"],
    },
    IgnoredArguments {
        action: "enable",
        arguments: &["source_path", "revision", "secret_name", "secret_id"],
    },
    IgnoredArguments {
        action: "disable",
        arguments: &["source_path", "revision", "secret_name", "secret_id"],
    },
    IgnoredArguments {
        action: "remove",
        arguments: &[
            "source_path",
            "scope",
            "topic_id",
            "revision",
            "secret_name",
            "secret_id",
        ],
    },
    IgnoredArguments {
        action: "grant_secret",
        arguments: &["source_path", "scope", "topic_id"],
    },
    IgnoredArguments {
        action: "revoke_secret",
        arguments: &["source_path", "scope", "topic_id", "secret_id"],
    },
];

pub(super) fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["list", "install", "enable", "disable", "remove", "grant_secret", "revoke_secret"],
                "description": "list: show the installed plugins. install: install the package at source_path and enable it. enable or disable: change where the installed plugin named by plugin serves. remove: remove the installed plugin named by plugin. grant_secret or revoke_secret: grant the secret the plugin asks for under secret_name, or take its grant away."
            },
            "source_path": {
                "type": "string",
                "minLength": 1,
                "description": "For install, the path on the gateway's host of the package directory: the directory holding the package's plugin.toml. It must be a place this conversation may already read; for one outside them, list the directory with file_list first, which asks the person about that place, and install from it once they allow it for this conversation."
            },
            "plugin": {
                "type": "string",
                "minLength": 1,
                "description": "For enable, disable, remove, grant_secret and revoke_secret, the installed plugin's name as list returns it."
            },
            "revision": {
                "type": "integer",
                "minimum": 1,
                "description": "For grant_secret and revoke_secret, the plugin's revision as list returns it. A call naming an earlier revision is refused, since a new revision starts with no secrets granted."
            },
            "secret_name": {
                "type": "string",
                "minLength": 1,
                "description": "For grant_secret and revoke_secret, the name of a secret the plugin asks for, from its secrets in list."
            },
            "secret_id": {
                "type": "string",
                "format": "uuid",
                "description": "For grant_secret, the id of the stored secret to grant: a managed secret owned by \"agent\", as the secret tool lists them."
            },
            "scope": {
                "type": "string",
                "enum": ["topic", "install", "none"],
                "description": "Where the change applies. topic: one topic, this conversation's unless topic_id names another. install: the whole install, every topic that has not switched the plugin off. none, for install only: install without enabling; a plugin installed for the first time is then enabled nowhere, and a new revision serves where the plugin is enabled already. Omitted: this conversation's topic, or the whole install when the conversation has no topic."
            },
            "topic_id": {
                "type": "string",
                "format": "uuid",
                "description": "With scope topic, the ID of the topic to change, from the topic list. Omitted: this conversation's topic."
            }
        },
        "required": ["action"],
        "additionalProperties": false,
        "oneOf": [
            { "properties": { "action": { "const": "list" } }, "maxProperties": 1 },
            { "properties": { "action": { "const": "install" } }, "required": ["source_path"] },
            {
                "properties": {
                    "action": { "enum": ["enable", "disable"] },
                    "scope": { "enum": ["topic", "install"] }
                },
                "required": ["plugin"]
            },
            {
                "properties": { "action": { "const": "remove" } },
                "required": ["plugin"],
                "maxProperties": 2
            },
            {
                "properties": { "action": { "const": "grant_secret" } },
                "required": ["plugin", "revision", "secret_name", "secret_id"]
            },
            {
                "properties": { "action": { "const": "revoke_secret" } },
                "required": ["plugin", "revision", "secret_name"]
            }
        ]
    })
}
