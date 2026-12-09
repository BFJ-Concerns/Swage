use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;

pub(super) const DESCRIPTION: &str = "List the installed plugins, install a plugin package from a \
     directory on the gateway's host, or enable or disable an installed plugin for the whole \
     install or one topic. A plugin runs its own code: it can add tools, steps of the turn and \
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
     It applies when the person asks to install, add, enable, switch on, disable or switch \
     off a plugin, or asks which plugins are installed or where one attaches. A plugin's own \
     settings are read and saved with `plugin_settings`.";

pub(super) const IGNORED: &[IgnoredArguments] = &[
    IgnoredArguments {
        action: "list",
        arguments: &["source_path", "plugin", "scope", "topic_id"],
    },
    IgnoredArguments {
        action: "install",
        arguments: &["plugin"],
    },
    IgnoredArguments {
        action: "enable",
        arguments: &["source_path"],
    },
    IgnoredArguments {
        action: "disable",
        arguments: &["source_path"],
    },
];

pub(super) fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["list", "install", "enable", "disable"],
                "description": "list: show the installed plugins. install: install the package at source_path and enable it. enable or disable: change where the installed plugin named by plugin serves."
            },
            "source_path": {
                "type": "string",
                "minLength": 1,
                "description": "For install, the path on the gateway's host of the package directory: the directory holding the package's plugin.toml. It must be a place this conversation may already read; for one outside them, list the directory with file_list first, which asks the person about that place, and install from it once they allow it for this conversation."
            },
            "plugin": {
                "type": "string",
                "minLength": 1,
                "description": "For enable and disable, the installed plugin's name as list returns it."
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
            }
        ]
    })
}
