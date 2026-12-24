use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;

pub(super) const DESCRIPTION: &str = "Read or change the reasoning effort of this session: how hard its model is asked to reason \
     on each turn, which the person otherwise chooses in the Effort menu of the message \
     composer. A session has either a level chosen for it or none, and with none each of its \
     turns takes the default effort of the model serving it.\n\n\
     `read` returns `effort`, the level chosen for the session, or null where none is chosen; \
     `model`, the id of the model the session's next turn runs on, as `model_list` gives it; \
     `model_default_effort`, the level a turn on that model takes while the session has none \
     chosen, or null where the model has no default and such a turn's requests carry no effort \
     setting; `effort_levels`, the levels that model is served at as asked, lowest first, as \
     `model_list` gives them, with `effort_switches_reasoning: true` beside them for a model \
     whose reasoning is only on or off; and `change_costs_cache`, whether a change of effort \
     costs this session its provider's prompt cache, as set out below. Where nothing describes \
     that model, as when it has since been removed from Settings, `model_default_effort` and \
     `effort_levels` are null.\n\n\
     `set` chooses a level for the session, or with `effort: null` clears its choice so that \
     its turns take the model's default again. It returns what `read` returns as things then \
     stand, with `previous_effort`, what was chosen before the call, and `status`: `changed`, \
     or `unchanged` where the session already had what the call asked for. A change is in \
     force from the session's next turn, so the turn that makes the call finishes at the \
     effort it started with, and it stays until it is changed again. The person sees it in the \
     Effort menu at once, and it is recorded in the audit trail against this session with the \
     effort before and after.\n\n\
     On some models a request at a different effort from the request before it loses the \
     provider's prompt cache, and the session's next turn then pays for the whole conversation \
     again where it would have read most of it from the cache. `change_costs_cache` is true \
     where that is so for the session's model, and where nothing describes the model, since \
     the loss cannot then be ruled out. The Effort menu asks the person before it makes a \
     change that costs the cache, while a `set` is made as given and carries no such \
     question. So where `change_costs_cache` is true and the person has asked for a different \
     effort without showing that they know of the cost, say what it costs and make the change \
     once they agree. Where it is false there is nothing to warn of.\n\n\
     It applies when the person asks what effort this session is running at, or asks for more \
     or less reasoning from here on. It reads and changes the calling session only: another \
     session's effort is changed with `conversation`'s `set_conversation_effort`, where you \
     have that tool, or in that session, by the person or by its own agent. A turn \
     that a workflow call or a delegation starts at an effort of its own runs at that effort \
     whatever the session's is. When a message from the person moves the session to another \
     model, a chosen level the new model is not served at is cleared, and the session takes \
     that model's default. The effort that every session on a model takes while none is chosen \
     for it is the model's `default_effort`, and whether a change of effort costs a model's \
     cache is its `effort_change_costs_cache`: both are settings of the whole installation, \
     read and changed with `model_provider`. The effort levels of the other models this \
     session could run on are in `model_list`.";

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
                "description": "Use read alone for this session's effort as it stands, with what its model offers and whether a change costs the provider's prompt cache. Use set to choose a level for the session or clear its choice; it needs `effort`, where null is a value to give and not the same as leaving the argument out."
            },
            "effort": {
                "type": ["string", "null"],
                "enum": ["off", "minimal", "low", "medium", "high", "xhigh", "max", null],
                "description": "For set: the level this session's turns ask for from its next turn on, or null for the model's default. The levels run from off, lowest, to max, highest. Null clears the session's own choice, so that each turn takes the default effort of whichever model serves it, which the result gives as `model_default_effort` for the session's present model. Choose a level from `effort_levels` as read returns it. A level outside that list is kept as given and served as `model_list` describes: at the nearest listed level below it, or at the lowest where none is below, with `off` never counting as either. Where the list is empty the model takes no effort setting and its requests carry none, whatever is chosen here. On a model that read gives with `effort_switches_reasoning: true`, which takes no level, `off` runs the session with reasoning off and every other level runs it with reasoning on, at a depth the model chooses."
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
