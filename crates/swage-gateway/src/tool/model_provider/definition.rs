use serde_json::{Value, json};

pub(super) const DESCRIPTION: &str = "List the model providers this installation is configured with and the models each \
     serves, or change a model's default reasoning effort and which provider and model are \
     the defaults. `list` returns every provider under its id with its display name, \
     protocol, endpoint and whether a credential is stored for it, and under each provider \
     its models: each model's id in the catalogue, the provider's own name for it, its \
     aliases, context window and default reasoning effort. It also names the default \
     provider and the default model, which a session uses when neither the person nor its \
     agent definition picks another. `update` changes one model's default effort, or makes \
     the named model or provider the default.\n\n\
     It applies when the person asks which providers or models are configured, or asks for \
     one of these defaults to be changed. For the model ids an agent definition or a \
     workflow call may name, and the effort levels each model is served at, use \
     `model_list`; to give one agent its own model, use `agent_definition`.\n\n\
     An `update` changes Settings for the whole installation, not only this session. It \
     is in force for turns that start after it, though a session whose model or effort was \
     chosen when it started keeps that choice, and it is written to the audit trail against \
     the calling session with the provider's state before and after. The person sees the \
     new value in Settings. Adding or removing a provider or a model, \
     changing an endpoint and storing a credential are done by the person in Settings: \
     this tool neither returns nor accepts a credential.";

pub(super) fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["list", "update"],
                "description": "Use list alone to read every provider with its models and the current defaults. Use update to change a default; it needs `provider` and at least one of `default_effort` and `make_default`."
            },
            "provider": {
                "type": "string",
                "description": "For update, the id of the provider as list returns it, not its display name."
            },
            "model": {
                "type": "string",
                "description": "For update, the catalogue id of one of that provider's models as list returns it: the model the change applies to. Leave it out to act on the provider itself."
            },
            "default_effort": {
                "type": ["string", "null"],
                "enum": ["off", "minimal", "low", "medium", "high", "xhigh", "max", null],
                "description": "For update with `model`: the reasoning effort a session on that model starts at unless the person chooses another when starting it. The levels run from off, lowest, to max, highest. A level the model does not offer is served at the nearest lower one it does; `model_list` shows the levels each model is served at as asked. Null clears the default, and requests to the model then carry no effort setting."
            },
            "make_default": {
                "const": true,
                "description": "For update: with `model`, makes that model the default model; without it, makes the provider the default provider. The one that was the default stops being it. To move a default, call update on the model or provider that should become it."
            }
        },
        "required": ["action"],
        "additionalProperties": false,
        "oneOf": [
            { "properties": { "action": { "const": "list" } }, "maxProperties": 1 },
            {
                "properties": { "action": { "const": "update" } },
                "required": ["provider"],
                "anyOf": [{ "required": ["default_effort"] }, { "required": ["make_default"] }]
            }
        ]
    })
}
