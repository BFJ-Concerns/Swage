use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;

pub(super) const DESCRIPTION: &str = "Lists, reads or changes installed plugins' settings. \
     Use plugin_package to install, enable or disable a plugin. Keep credentials in the secret store.\n\n\
     Read the section before editing. For a section that varies by model, pass the model's \
     catalogue key or omit it for the defaults. Read and save return the plugin revision, \
     effective values and, for a key, whether it has an override (overridden).\n\n\
     Save with the same plugin, section and optional key. Copy the entire read result into \
     baseline and send only your edits in values. Fields omitted or unchanged from baseline \
     keep their latest values. To return a model to the defaults, send values: null with \
     its baseline.\n\n\
     Swage refuses the save if the plugin revision changed, the override you read was removed \
     or the settings you want to reset changed. Read again and reapply only the requested \
     change to the fresh reading. If edits conflict, ask the person which to keep.\n\n\
     Saving a values object pins the whole resulting section for this installation. Swage \
     records a configuration_change in this session whenever stored settings change, even \
     if pinning inherited fields leaves effective values unchanged. An identical repeat \
     leaves no such entry.";

pub(super) const IGNORED: &[IgnoredArguments] = &[
    IgnoredArguments {
        action: "list",
        arguments: &["plugin", "section", "key", "revision", "values", "baseline"],
    },
    IgnoredArguments {
        action: "read",
        arguments: &["revision", "values", "baseline"],
    },
];

pub(super) fn parameters() -> Value {
    let field = json!({
        "type": ["string", "boolean", "integer"],
        "minimum": i32::MIN,
        "maximum": i32::MAX
    });
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["list", "read", "save"],
                "description": "Use list to find plugin sections, their fields, what they vary by and the catalogue keys each selector offers. Use read for one section's effective settings and save to edit them or clear a model override."
            },
            "plugin": {
                "type": "string",
                "description": "For read and save, the installed plugin name returned by list."
            },
            "section": {
                "type": "string",
                "description": "For read and save, the section name listed under that plugin. Use its name even when its display label differs."
            },
            "key": {
                "type": "string",
                "minLength": 1,
                "description": "For read and save of one catalogue entry, use a key from list under the section's varies_by dimension. Omit for the section defaults."
            },
            "revision": {
                "type": "integer",
                "minimum": 1,
                "maximum": u32::MAX,
                "description": "For save, copy the plugin revision from the original read, even when you also send it in baseline."
            },
            "baseline": {
                "type": "object",
                "description": "Copy the complete read result for this plugin, section and optional key, including revision, values and overridden when present. Use the original reading for edits and resets.",
                "properties": {
                    "revision": { "type": "integer", "minimum": 1, "maximum": u32::MAX },
                    "values": { "type": "object", "additionalProperties": field },
                    "overridden": { "type": "boolean" }
                },
                "required": ["revision", "values"],
                "additionalProperties": false
            },
            "values": {
                "type": ["object", "null"],
                "additionalProperties": field,
                "description": "Use field names and keep their types. Without baseline, an object replaces the whole section and must include every declared field. Preserve unedited choices even if no longer offered. When changing a field in selectors, use a key from list for that selector or an empty string for no selection. For completion_model, an empty string uses the conversation's model."
            }
        },
        "required": ["action"],
        "additionalProperties": false,
        "oneOf": [
            { "properties": { "action": { "const": "list" } }, "maxProperties": 1 },
            { "properties": { "action": { "const": "read" } }, "required": ["plugin", "section"], "maxProperties": 4 },
            { "properties": { "action": { "const": "save" } }, "required": ["plugin", "section", "revision", "values"] }
        ]
    })
}
