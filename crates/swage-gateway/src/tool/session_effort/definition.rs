use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;
use swage_tool::tool::AboutOtherTools;

pub(super) const DESCRIPTION: &str = "Read or change the reasoning effort of this session: \
     how hard its model is asked to reason on each turn. Use it when the person asks what \
     effort this session is running at, or for more or less reasoning from here on. \
     Another conversation's effort is read and set with `conversation`'s \
     `get_conversation_effort` and `set_conversation_effort`. The default every session on \
     a model starts from is an installation setting, which this tool does not change: \
     `default_effort` in `model_provider` does.\n\n\
     `read` returns `effort`, the level chosen for the session, or null where each turn \
     takes `model_default_effort`; `model`, which its next turn runs on; `effort_levels`, \
     the levels that model serves as asked, lowest first; and `change_costs_cache`. Where \
     nothing describes the model, the default and the levels are null.\n\n\
     `set` changes the effort from the next turn until it is changed again, and returns \
     the same with `previous_effort` and `status`. A move to a model that does not serve \
     the level chosen clears it.\n\n\
     Where `change_costs_cache` is true, the turn after a change cannot use the provider's \
     prompt cache and pays for the whole conversation again. `set` does not ask the person \
     about that. So where they have not shown that they know of the cost, say what it is, \
     and make the change once they agree.";

/// The stretches of [`DESCRIPTION`] that are only about other tools.
pub(super) const ABOUT_OTHER_TOOLS: &[AboutOtherTools] = &[
    AboutOtherTools {
        tools: &["conversation"],
        text: " Another conversation's effort is read and set with `conversation`'s \
            `get_conversation_effort` and `set_conversation_effort`.",
    },
    AboutOtherTools {
        tools: &["model_provider"],
        text: ": `default_effort` in `model_provider` does",
    },
];

pub(super) const IGNORED: &[IgnoredArguments] = &[IgnoredArguments {
    action: "read",
    arguments: &["effort"],
}];

pub(super) fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["read", "set"],
                "description": "`read` takes nothing else. `set` needs `effort`, for which null is a value to give."
            },
            "effort": {
                "type": ["string", "null"],
                "enum": ["off", "minimal", "low", "medium", "high", "xhigh", "max", null],
                "description": "For `set`: a level from `effort_levels`, or null to clear the \
                    session's choice. With `effort_switches_reasoning` true, `off` turns reasoning \
                    off and any other level turns it on at the model's own depth. A level that is \
                    not listed falls back to the next lower one or, failing that, the lowest, and \
                    never to `off`. Where only `off` is listed, any other leaves the model to its \
                    own default. An empty list means that no effort is sent."
            }
        },
        "required": ["action"],
        "additionalProperties": false,
        "oneOf": [
            { "properties": { "action": { "const": "read" } }, "maxProperties": 1 },
            { "properties": { "action": { "const": "set" } }, "required": ["effort"] }
        ]
    })
}

#[cfg(test)]
mod tests {
    use swage_tool::normalisation::without_ignored_arguments;
    use swage_tool::validation::validate_tool_schema;

    use super::*;

    fn check(call: Value) -> Result<(), String> {
        let call = without_ignored_arguments(call, "action", IGNORED);
        validate_tool_schema(super::super::NAME, &parameters(), &call)
            .map_err(|error| error.to_string())
    }

    /// The model's default is asked for with an explicit null, which the
    /// schema tells apart from a `set` that names no effort at all.
    #[test]
    fn a_set_takes_a_level_or_null_and_is_refused_without_either() {
        check(json!({"action": "read"})).unwrap();
        check(json!({"action": "read", "effort": "high"})).unwrap();
        check(json!({"action": "set", "effort": "high"})).unwrap();
        check(json!({"action": "set", "effort": null})).unwrap();

        let missing = check(json!({"action": "set"})).unwrap_err();
        assert!(missing.contains("\"effort\""), "{missing}");
        check(json!({"action": "set", "effort": "highest"})).unwrap_err();
        check(json!({"action": "set", "effort": "high", "session_id": "another"})).unwrap_err();
    }
}
