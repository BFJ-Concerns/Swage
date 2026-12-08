use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;

pub(super) const DESCRIPTION: &str = "List, read or change the settings sections declared by installed plugins. \
     A read returns the serving plugin revision and the values the plugin uses, \
     including defaults for fields without a compatible saved value. A save \
     replaces the whole section for this installation and is recorded against \
     the calling session. If a save is refused because the revision changed, \
     read the section again and apply the intended edit to the new values. \
     Keep credentials in the secret store. Installing, enabling and disabling plugins \
     is plugin_package.";

pub(super) const IGNORED: &[IgnoredArguments] = &[
    IgnoredArguments {
        action: "list",
        arguments: &["plugin", "section", "revision", "values"],
    },
    IgnoredArguments {
        action: "read",
        arguments: &["revision", "values"],
    },
];

pub(super) fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["list", "read", "save"],
                "description": "Use list alone to discover plugins and their declared sections and fields. Use read for one section's effective values and revision. Use save to store the edited section."
            },
            "plugin": {
                "type": "string",
                "description": "For read and save, the installed plugin name returned by list."
            },
            "section": {
                "type": "string",
                "description": "For read and save, the section name listed under that plugin. Use its name even when its display label differs."
            },
            "revision": {
                "type": "integer",
                "minimum": 1,
                "maximum": u32::MAX,
                "description": "For save, copy the revision returned by the read of this plugin section that supplied the values you edited."
            },
            "values": {
                "type": "object",
                "additionalProperties": {
                    "type": ["string", "boolean", "integer"],
                    "minimum": i32::MIN,
                    "maximum": i32::MAX
                },
                "description": "For save, start with the values object from read and change the requested fields. Include every declared field under its field name, preserving the other values and each field's type."
            }
        },
        "required": ["action"],
        "additionalProperties": false,
        "oneOf": [
            { "properties": { "action": { "const": "list" } }, "maxProperties": 1 },
            { "properties": { "action": { "const": "read" } }, "required": ["plugin", "section"], "maxProperties": 3 },
            { "properties": { "action": { "const": "save" } }, "required": ["plugin", "section", "revision", "values"] }
        ]
    })
}
