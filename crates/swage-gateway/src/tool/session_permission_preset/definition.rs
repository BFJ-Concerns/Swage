use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;

pub(super) const DESCRIPTION: &str = "Read or switch the permission preset of the session you are in: how much it asks the \
     person before it acts, and how its commands are confined. Under `workspace` the \
     session works inside its workspace without asking, sandboxed, and asks the person at \
     the boundary: a location outside the ones it was granted, a site the browser has not \
     been allowed on. Under `read_only` it reads, searches and browses, every call that \
     would change something is refused, and it asks nothing. Under `unrestricted` it asks \
     nothing and its commands run without the sandbox, on anything its tools reach. No \
     preset changes which tools the session may call. `read` returns the preset in force. \
     `switch` puts the session under the preset it names, with no confirmation from the \
     person, and returns what that did: the preset before the call as `previous_preset`, \
     the one in force after it as `preset`, and as `status` either `changed`, or \
     `unchanged` where the session was already under the preset named and both fields \
     name it. A change is written to the audit trail against this session with the preset \
     before and after, and the person sees the new preset on the session's preset \
     control. An `unchanged` call changes nothing: it stops no work and writes no change \
     to the audit trail, though the call itself is recorded like any other tool \
     call.\n\n\
     It applies when the person asks for this session to be made read-only, to stop \
     asking, or to be put back as it was. The preset new sessions start under, for a topic \
     or for the whole installation, is set with `security_settings`.\n\n\
     A change to a stricter preset, which is any change to `read_only` or away from \
     `unrestricted`, takes effect at once. Other work running in this session is stopped, \
     and every further tool call in this turn is refused, so make it the turn's last call \
     and tell the person in your reply what the result says changed. Calls run under the \
     new preset from the next turn. A change to a looser preset leaves this turn as it is \
     and applies from the next one. Under `read_only` a switch is refused like any other \
     change: the person switches the session back from the conversation.";

pub(super) const IGNORED: &[IgnoredArguments] = &[IgnoredArguments {
    action: "read",
    arguments: &["preset"],
}];

pub(super) fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["read", "switch"],
                "description": "Use read alone for the preset this session is under. Use switch to put it under `preset`; the result says whether that changed it."
            },
            "preset": {
                "type": "string",
                "enum": ["workspace", "read_only", "unrestricted"],
                "description": "For switch, the preset to put this session under. Naming the preset already in force changes nothing, and the result says `unchanged`."
            }
        },
        "required": ["action"],
        "additionalProperties": false,
        "oneOf": [
            { "properties": { "action": { "const": "read" } }, "maxProperties": 1 },
            { "properties": { "action": { "const": "switch" } }, "required": ["preset"] }
        ]
    })
}
