use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;

pub(super) const DESCRIPTION: &str = "List, read or change installed plugins' settings. \
     For a section that varies by model, pass the catalogue key to read or change one model's values. \
     Omit the key to read or change the section defaults. A read returns the serving revision, \
     the effective values and, for a catalogue key, whether it has an override. \
     A save replaces the addressed values for this installation and is recorded against the calling session. \
     If the revision changed, read the same section and key again before saving. \
     Keep credentials in the secret store. Installing, enabling and disabling plugins \
     is plugin_package.";

pub(super) const IGNORED: &[IgnoredArguments] = &[
    IgnoredArguments {
        action: "list",
        arguments: &["plugin", "section", "key", "revision", "values"],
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
                "description": "Use list to discover plugin sections, their fields, which fields choose from listed keys, what they vary by and valid catalogue keys. Use read for one section's effective values and revision. Use save to store the edited section."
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
                "description": "For save, copy the revision returned by the read of this section and key that supplied the values you edited."
            },
            "values": {
                "type": ["object", "null"],
                "additionalProperties": {
                    "type": ["string", "boolean", "integer"],
                    "minimum": i32::MIN,
                    "maximum": i32::MAX
                },
                "description": "For save, start with the values object from read and change the requested fields. Include every declared field under its field name, preserving the other values and each field's type. A field that list names under the section's selectors chooses from the keys list gives for that selector. For completion_model, the model the plugin asks for completions of its own, an empty string chooses the conversation's model instead. With a key, pass null to clear its override and use the section defaults."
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
