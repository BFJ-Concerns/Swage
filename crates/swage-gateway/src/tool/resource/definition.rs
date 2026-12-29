//! What the model reads of a resource's tool: its description, its
//! parameters and what `explain` returns.
//!
//! The description is the resource's own account of itself, then
//! [`CALLING`], which is the same for every resource, then one line for
//! each operation, made from its route in the manifest, with the names its
//! `path` and `query` values take.

use serde_json::{Value, json};
use swage_protocol::client::routes::{ParameterType, Route};

use super::{OPERATION, reads};

/// How any resource's tool is called, and what a call does.
const CALLING: &str = "Each call runs one operation, named in `operation`. The operations are \
     listed below. One marked as a reading returns what is stored and changes nothing. Every \
     other operation makes its change when it is called. The tool itself does not ask the \
     person first; a conversation whose permissions have it ask before it acts puts the call to \
     them, and the change is made once they allow it. The change is made as the person's own \
     screen makes it: the same checks decide whether it is accepted, it takes effect as theirs \
     would, and it is recorded in the audit trail against this session.\n\n\
     An operation can take three things. `path` holds the values that say which item it \
     acts on, under the names its line below gives. `query` holds values that narrow a \
     reading, also under the names its line gives. `body` holds what a change sets. To learn what an operation takes, call it \
     with `explain` set to true: that runs nothing, and returns the names and types of its \
     `path` and `query` values and the JSON Schema of its `body`. Do that before the first \
     call of an operation that takes a body, since nothing else gives the body's shape, and \
     use a reading to see what stands before changing it.\n\n\
     A call returns what the operation answered: for a reading, what is stored; for a \
     change, usually the item as it now stands, or `status` alone where the operation \
     answers nothing. If an error leaves the outcome uncertain, read the item again \
     before repeating the change.";

/// A resource tool's description: its own account, how it is called, and
/// its operations.
pub(super) fn description(about: &str, operations: &[Route]) -> String {
    let mut text = format!("{about}\n\n{CALLING}\n\nOperations:");
    for route in operations {
        text.push_str("\n- `");
        text.push_str(route.operation_id);
        text.push_str(if reads(route) { "` (reading): " } else { "`: " });
        text.push_str(route.summary);
        push_names(
            &mut text,
            "Path",
            route.path_parameters.iter().map(|given| given.name),
        );
        push_names(
            &mut text,
            "Query",
            route
                .query_parameters
                .iter()
                .map(|given| given.name.as_str()),
        );
        if route.request.is_some() {
            text.push_str(" Takes a body.");
        }
    }
    text
}

/// Add to `text` the `names` of the values an operation takes in `part`,
/// where it takes any.
fn push_names<'a>(text: &mut String, part: &str, names: impl Iterator<Item = &'a str>) {
    let names: Vec<String> = names.map(|name| format!("`{name}`")).collect();
    if !names.is_empty() {
        text.push_str(&format!(" {part}: {}.", names.join(", ")));
    }
}

/// The parameters every resource's tool takes, with this resource's
/// operations as the values of `operation`.
pub(super) fn parameters(operations: &[Route]) -> Value {
    let names: Vec<&str> = operations.iter().map(|route| route.operation_id).collect();
    json!({
        "type": "object",
        "properties": {
            OPERATION: {
                "type": "string",
                "enum": names,
                "description": "The operation to run, by its name in the tool's description."
            },
            "explain": {
                "type": "boolean",
                "description": "True returns what the operation takes, with the schema of its body, and runs nothing. Left out or false, the operation runs."
            },
            "path": {
                "type": "object",
                "additionalProperties": { "type": ["string", "integer", "boolean"] },
                "description": "The values that say which item the operation acts on, each under the name the operation's line in the description gives it. An id comes from an earlier reading. Leave it out for an operation whose line names none."
            },
            "query": {
                "type": "object",
                "additionalProperties": { "type": ["string", "integer", "boolean"] },
                "description": "Values that narrow what a reading returns, each under the name the operation's line in the description gives it. Leave it out to read without narrowing, unless `explain` marks a value as required."
            },
            "body": {
                "type": "object",
                "description": "What the operation is sent: for a change, the change itself, in the shape `explain` returns for the operation. Leave it out for an operation that takes no body."
            }
        },
        "required": [OPERATION],
        "additionalProperties": false
    })
}

/// What `explain` returns for an operation: everything a call of it takes.
pub(super) fn explanation(route: &Route) -> Value {
    let path: Vec<Value> = route
        .path_parameters
        .iter()
        .map(|parameter| json!({ "name": parameter.name, "type": value_type(parameter.kind) }))
        .collect();
    let query: Vec<Value> = route
        .query_parameters
        .iter()
        .map(|parameter| {
            json!({
                "name": parameter.name,
                "type": value_type(parameter.kind),
                "required": parameter.required,
            })
        })
        .collect();
    json!({
        "operation": route.operation_id,
        "does": route.summary,
        "reading": reads(route),
        "path": path,
        "query": query,
        "body": route.request_schema(),
        "body_required": route.request.is_some() && !route.request_optional,
    })
}

/// A path or query value's type, in the words `explain` uses for it.
fn value_type(kind: ParameterType) -> &'static str {
    match kind {
        ParameterType::Uuid => "id",
        ParameterType::String => "text",
        ParameterType::Boolean => "true or false",
    }
}
