use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;

pub(super) const DESCRIPTION: &str = "List the installed plugins, install a plugin package from a \
     directory on the gateway's host, enable or disable an installed plugin for the whole \
     install or one topic, remove one, or grant a plugin a stored secret it asks for and take \
     the grant away. A plugin runs its own code: it can add tools, steps of the turn and \
     hooks that see messages and tool calls, and these serve in every conversation where the \
     plugin is enabled. So the person may be asked to approve a change before it is made, and \
     each is recorded against this conversation.\n\n\
     `list` returns each plugin's name, version and revision, whether it loads, where it is \
     enabled (`enabled_for_install`, and the topics that enable or disable it on their own), \
     the host grants it asks for, the tools, steps and hooks it provides, the browser controls \
     it can replace and the buttons it puts under a reply (`browser_controls` and \
     `reply_controls`, each with what serves it for the install and in this \
     conversation's topic), the secrets it asks \
     for (`secrets`: each with its `name`, its `description` and `granted_secret_id`, the id \
     of the stored secret granted to it, or null), and `placements`: \
     where it attaches itself in the turn, each with an `outcome` saying whether it serves \
     (`placed`), is placed by the turn's own configuration instead (`taken_by_revision`), is \
     declined or refused (with the reason), or is `inactive` because the plugin is enabled \
     nowhere or does not load.\n\n\
     `install` checks and installs the package at `source_path`. An existing plugin of the \
     same name gets a new revision. Approval covers only the package and changes the \
     person saw. If Swage refuses an install because either has changed, tell the person \
     nothing was installed. Use a new `install` call to get fresh approval for the current \
     package and what it would change.\n\n\
     Installing a provider wrapper package leaves enablement unchanged whatever the scope. \
     A wrapper takes effect only after you place its revision in the provider call list \
     with `settings` and the gateway restarts. Installation enables other plugins in the \
     chosen scope unless `scope` is `none`. `enable` and `disable` change one scope's answer. \
     A topic's own answer overrides the install's for that topic.\n\n\
     Each change returns a summary in `changed`. All but `remove` also return the updated \
     `plugin` as `list` shows it.\n\n\
     `remove` takes an installed plugin out of the whole install: its tools, steps and hooks \
     stop serving everywhere, and its enablement, its secret grants and its saved settings \
     are cleared. A plugin shipped with Swage cannot be removed, only disabled.\n\n\
     A plugin's code reads a credential only through a secret it asks for, once a stored \
     secret has been granted to it. `grant_secret` grants the stored secret `secret_id` to \
     the secret the plugin asks for as `secret_name`, and the plugin's code can read its \
     value from then on; `revoke_secret` takes the grant away. You may grant only a \
     secret owned by \"agent\", which is one an agent stored with `secret`, until \
     the person gives it a value themselves: from then it is theirs. Any other is the \
     person's to grant on the Plugins page. A grant an agent made ends when the person gives \
     the secret a value of their own, so a `granted_secret_id` that has become null may mean \
     that, and the secret is then the person's to grant again. The secret you grant must also \
     be active, and scoped `global` or to this plugin. A grant belongs to one revision of the \
     plugin: both actions name the `revision` that `list` gives and are refused for any other, \
     and a new revision starts with nothing granted.\n\n\
     It applies when the person asks to install, add, enable, switch on, disable, switch \
     off or remove a plugin, to give a plugin a credential it needs or take one away, or \
     asks which plugins are installed or where one attaches. A plugin's own \
     settings are read and saved with `plugin_settings`, and a secret is stored with \
     `secret`.";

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
                "description": "list: show the installed plugins. install: install the package at source_path. enable or disable: change where the installed plugin named by plugin serves. remove: take the installed plugin named by plugin out of the whole install. grant_secret: grant the stored secret secret_id to the secret the plugin asks for as secret_name. revoke_secret: take away what is granted to secret_name."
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
                "description": "For grant_secret and revoke_secret, the plugin's revision as list returns it. A call naming any other revision is refused: a grant belongs to the revision it was made for, and a new revision starts with none."
            },
            "secret_name": {
                "type": "string",
                "minLength": 1,
                "description": "For grant_secret and revoke_secret, the name of a secret the plugin asks for, from its `secrets` in list."
            },
            "secret_id": {
                "type": "string",
                "format": "uuid",
                "description": "For grant_secret, the id of the stored secret to grant, as the secret tool lists it: an active secret owned by \"agent\", scoped global or to this plugin."
            },
            "scope": {
                "type": "string",
                "enum": ["topic", "install", "none"],
                "description": "Where to enable or disable the plugin. Installing a provider wrapper package leaves enablement unchanged for every scope. topic: one topic, this conversation's unless topic_id names another. install: the whole install, every topic that has not switched the plugin off. none, for install only: keep existing enablement choices. A new plugin is then enabled nowhere. Omitted: the topic topic_id names; without topic_id, this conversation's topic, or the whole install when the conversation has no topic."
            },
            "topic_id": {
                "type": "string",
                "format": "uuid",
                "description": "The ID of the topic to change, from the topic list. Given without scope, it means scope topic; with scope install or none it is refused. Omitted with scope topic: this conversation's topic."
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
