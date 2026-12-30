use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;

pub(super) const DESCRIPTION: &str = "List the installed plugins, install a plugin package \
     from a directory on the gateway's host, enable or disable a plugin for the whole \
     install or one topic, remove one, or grant it a stored secret and take the grant \
     away. A plugin runs its own code wherever it is enabled: tools, steps of the turn, \
     and hooks that see messages and tool calls. Use it when the person asks for one of \
     these, or which plugins are installed or where one attaches. A plugin's own settings \
     are `plugin_settings`'s, and a secret is stored with `secret`.\n\n\
     `list` gives each plugin's version and `revision`, whether it loads, where it is \
     enabled, the host grants it asks for, and what it provides: tools, steps, hooks, \
     browser controls and buttons under a reply, with what serves each control. \
     `placements` says where it attaches in the turn, each with an `outcome`: `placed`, \
     `taken_by_revision` where the turn graph places it instead, declined or refused with \
     the reason, or `inactive`. `secrets` are those it asks for, each with the \
     `granted_secret_id` or null. Each change returns a summary in \
     `changed`. All but `remove` also return the updated `plugin`, with control choices \
     for the target topic where one was changed.\n\n\
     `install` checks and installs the package at `source_path`. Under a name already \
     installed, it becomes that plugin's new revision. Approval covers only the package and \
     changes the person saw. If Swage refuses an install because either has changed, tell \
     the person nothing was installed. Use a new `install` call to get fresh approval for \
     the current package and what it would change.\n\n\
     Installing a provider wrapper package leaves enablement unchanged whatever the scope. \
     Changes to the provider call list made with `settings` take effect on restart. \
     Installing a revision can immediately block or restore calls under the current list. \
     Installation enables other plugins in the \
     chosen scope unless `scope` is `none`. A topic's own `enable` or `disable` overrides \
     the install's there. `remove` takes a plugin out everywhere, with its \
     enablement, its grants and its saved settings. One shipped with Swage can only be \
     disabled.\n\n\
     A plugin's code reads a credential only once a stored secret is granted to the name \
     it asks for. You may grant only an active secret owned by \"agent\", which is one an \
     agent stored with `secret`, scoped `global` or to this plugin. Once the person gives \
     such a secret a value of their own it is theirs and the grant ends, which may be why \
     a `granted_secret_id` has become null. Any other secret is theirs to grant, on the \
     Plugins page. A grant belongs to one revision, and a new one starts with none.";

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
                "description": "`install` needs `source_path`. `enable`, `disable` and `remove` \
                    need `plugin`. `grant_secret` needs `plugin`, `revision`, `secret_name` and \
                    `secret_id`, and `revoke_secret` the first three."
            },
            "source_path": {
                "type": "string",
                "minLength": 1,
                "description": "The package's directory on the gateway's host, the one that holds \
                    its plugin.toml. This conversation has to be able to read it already. For one \
                    outside its folders, first list the directory from a shell with \
                    `folder.read:<path>` in that call's `needs`, and install from it once the \
                    person allows it for this conversation."
            },
            "plugin": {
                "type": "string",
                "minLength": 1,
                "description": "The installed plugin's name, as `list` gives it."
            },
            "revision": {
                "type": "integer",
                "minimum": 1,
                "description": "The plugin's `revision`, as `list` gives it now. Any other is refused."
            },
            "secret_name": {
                "type": "string",
                "minLength": 1,
                "description": "The name of one of the plugin's `secrets` in `list`."
            },
            "secret_id": {
                "type": "string",
                "format": "uuid",
                "description": "The `id` of the stored secret to grant, as `secret` lists it."
            },
            "scope": {
                "type": "string",
                "enum": ["topic", "install", "none"],
                "description": "Where the change applies: `topic`, for `topic_id` or else this \
                    conversation's topic; `install`, for every topic that has not switched the \
                    plugin off; or, for `install` only, `none`, which leaves a new plugin enabled \
                    nowhere and has a new revision serve where the plugin is enabled already. Left \
                    out: the topic `topic_id` names, else this conversation's topic, else the \
                    whole install. Installing a provider wrapper package leaves enablement \
                    unchanged for every scope."
            },
            "topic_id": {
                "type": "string",
                "format": "uuid",
                "description": "The topic to change, by its id. Refused with `scope` `install` or `none`."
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
