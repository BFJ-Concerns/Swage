//! What the model reads of a resource's tool: its description, its
//! parameters and what `explain` returns.
//!
//! The description is the resource's own account of itself, then
//! [`CALLING`], which is the same for every resource, then one line for
//! each operation, made from its route in the manifest, with the names its
//! `path` and `query` values take.

use serde_json::{Value, json};
use swage_protocol::client::routes::ParameterType;

use super::{OPERATION, Operation, reads};

/// How any resource's tool is called, and what a call does.
const CALLING: &str = "Each call runs one `operation` from the list below. A reading \
     changes nothing. Any other makes its change when it runs, as the person's own screen \
     would, and is recorded against this session; where it waits for the person's yes, \
     Swage asks them itself. Before the first call of an operation that takes a body, call \
     it with `explain` true, which runs nothing and returns the body's schema with what \
     each field does. Before you change something, read how it stands. If an \
     error leaves the outcome uncertain, read the item again before repeating the change.";

/// A resource tool's description: its own account, how it is called, and
/// its operations.
pub(super) fn description(about: &str, operations: &[Operation]) -> String {
    let mut text = format!("{about}\n\n{CALLING}\n\nOperations:");
    for op in operations {
        let route = &op.route;
        text.push_str("\n- `");
        text.push_str(route.operation_id);
        text.push_str(if reads(route) { "` (reading): " } else { "`: " });
        text.push_str(op.summary());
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
        if let Some(view) = op.view() {
            push_names(
                &mut text,
                "View",
                view["properties"]
                    .as_object()
                    .into_iter()
                    .flat_map(|fields| fields.keys().map(String::as_str)),
            );
        }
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
pub(super) fn parameters(operations: &[Operation]) -> Value {
    let names: Vec<&str> = operations.iter().map(|op| op.route.operation_id).collect();
    let mut schema = json!({
        "type": "object",
        "properties": {
            OPERATION: {
                "type": "string",
                "enum": names,
                "description": "The operation to run."
            },
            "explain": {
                "type": "boolean",
                "description": "True returns what the operation takes, with the schema of its body, and runs nothing."
            },
            "path": {
                "type": "object",
                "additionalProperties": { "type": ["string", "integer", "boolean"] },
                "description": "The values the operation's line gives after `Path`, each under its name there. An id comes from an earlier reading."
            },
            "query": {
                "type": "object",
                "additionalProperties": { "type": ["string", "integer", "boolean"] },
                "description": "The values the operation's line gives after `Query`, each under its name there. They narrow a reading, and can be left out unless `explain` marks one as required."
            },
            "body": {
                "type": "object",
                "description": "What an operation that takes a body is sent, in the shape `explain` returns."
            }
        },
        "required": [OPERATION],
        "additionalProperties": false
    });
    // A single operation can describe its view directly. For the whole
    // tool keep the selector enum at the root for grants and discovery.
    if let [op] = operations {
        if let Some(view) = op.view() {
            schema["properties"]["view"] = view;
        }
    } else {
        let mut choices = Vec::new();
        let mut plain = Vec::new();
        for op in operations {
            let id = op.route.operation_id;
            if let Some(view) = op.view() {
                choices.push(json!({"properties": {OPERATION: {"const": id}, "view": view}}));
            } else {
                plain.push(id);
            }
        }
        if !choices.is_empty() {
            if !plain.is_empty() {
                choices.push(json!({"properties": {OPERATION: {"enum": plain}, "view": false}}));
            }
            schema["properties"]["view"] = json!({"type":"object"});
            schema["oneOf"] = Value::Array(choices);
        }
    }
    schema
}

/// The schema for running just this route. In particular a body's local
/// references must still resolve from the root of the tool arguments.
pub(super) fn operation_parameters(op: &Operation) -> Value {
    let route = &op.route;
    let mut schema = parameters(std::slice::from_ref(op));
    // Inspection returns before the route reads any of these values.
    // Keep the ordinary argument types for inspection and apply the
    // route's own constraints only when the caller wants it to run.
    let mut execution = serde_json::Map::new();
    let mut required = Vec::new();
    let mut describe = |key: &'static str, fields: Vec<(&str, ParameterType, bool)>| {
        if fields.is_empty() {
            schema["properties"]
                .as_object_mut()
                .expect("declared fields")
                .remove(key);
            return;
        }
        let mut properties = json!({});
        let mut needed = Vec::new();
        for (name, kind, mandatory) in fields {
            let mut property = json!({"type": kind.openapi_type()});
            if let Some(format) = kind.openapi_format() {
                property["format"] = json!(format);
            }
            properties[name] = property;
            if mandatory {
                needed.push(name);
            }
        }
        if !needed.is_empty() {
            required.push(key);
        }
        execution.insert(key.into(), json!({
            "type":"object", "properties":properties, "required":needed, "additionalProperties":false
        }));
    };
    describe(
        "path",
        route
            .path_parameters
            .iter()
            .map(|p| (p.name, p.kind, true))
            .collect(),
    );
    describe(
        "query",
        route
            .query_parameters
            .iter()
            .map(|p| (p.name.as_str(), p.kind, p.required))
            .collect(),
    );
    if let Some(mut body) = route.request_schema() {
        schema["$defs"] = body
            .as_object_mut()
            .expect("request schema")
            .remove("$defs")
            .expect("schema definitions");
        execution.insert("body".into(), body);
        if !route.request_optional {
            required.push("body");
        }
    } else {
        schema["properties"]
            .as_object_mut()
            .expect("declared fields")
            .remove("body");
    }
    if !execution.is_empty() {
        schema["if"] = json!({
            "properties": {"explain": {"const": true}}, "required": ["explain"]
        });
        schema["else"] = json!({"properties": execution, "required": required});
    }
    schema
}

/// What `explain` returns for an operation: everything a call of it takes.
pub(super) fn explanation(op: &Operation) -> Value {
    let route = &op.route;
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
    let mut answer = json!({
        "operation": route.operation_id,
        "does": op.summary(),
        "reading": reads(route),
        "path": path,
        "query": query,
        "body": route.request_schema(),
        "body_required": route.request.is_some() && !route.request_optional,
    });
    if let Some(view) = op.view() {
        answer["view"] = view;
    }
    answer
}

/// A path or query value's type, in the words `explain` uses for it.
fn value_type(kind: ParameterType) -> &'static str {
    match kind {
        ParameterType::Uuid => "id",
        ParameterType::String => "text",
        ParameterType::Boolean => "true or false",
    }
}
