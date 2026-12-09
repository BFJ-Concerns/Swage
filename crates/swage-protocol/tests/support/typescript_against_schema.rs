//! Holds each generated TypeScript object type to the canonical JSON Schema
//! of the same name: a property the schema lets a producer leave out is
//! optional in TypeScript, a property whose schema admits null admits null
//! in TypeScript, and a property whose schema accepts any JSON accepts any
//! value in TypeScript; each arm of a tagged union is compared with the
//! TypeScript arm carrying the same tag. Narrower views of free-form values
//! belong to consumers, after they check the value. Where the two disagree, a value the wire contract
//! accepts is a type error to a TypeScript consumer, and the schema wins.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::Value;

/// One property of a schema object, as the schema states it.
struct SchemaProperty {
    required: bool,
    nullable: bool,
    /// The schema accepts any JSON value.
    any_json: bool,
    /// The single value the schema allows, as TypeScript writes it as a
    /// literal type: the tag that names a union arm.
    literal: Option<String>,
}

/// One member of a TypeScript object literal.
struct TypeScriptMember {
    optional: bool,
    nullable: bool,
    /// The member's type accepts any JSON value.
    any_json: bool,
    /// The member's type, as written.
    ty: String,
}

/// Every disagreement between the `documents`' object types and the
/// TypeScript bindings in `bindings`, as `Type.property: what differs`.
pub fn disagreements(documents: &[Value], bindings: &Path) -> Vec<String> {
    let mut offenders = BTreeSet::new();
    for document in documents {
        let Some(definitions) = document.get("$defs").and_then(Value::as_object) else {
            continue;
        };
        for (name, definition) in definitions {
            let Ok(binding) = std::fs::read_to_string(bindings.join(format!("{name}.ts"))) else {
                continue;
            };
            let Some(alternatives) = typescript_alternatives(&binding, name) else {
                continue;
            };
            for shape in object_shapes(definition, definitions) {
                let Some(members) = alternatives
                    .iter()
                    .find(|members| corresponds(&shape, members))
                else {
                    offenders.insert(format!(
                        "{name}: no TypeScript arm has the properties and tag of {{{}}}",
                        shape.keys().cloned().collect::<Vec<_>>().join(", ")
                    ));
                    continue;
                };
                for (property, stated) in &shape {
                    let member = &members[property.as_str()];
                    if !stated.required && !member.optional {
                        offenders.insert(format!(
                            "{name}.{property}: the schema lets a producer leave it out"
                        ));
                    }
                    if stated.any_json && !member.any_json {
                        offenders.insert(format!(
                            "{name}.{property}: the schema accepts any JSON value"
                        ));
                    }
                    if stated.nullable && !member.nullable && !nullable_alias(&member.ty, bindings)
                    {
                        offenders.insert(format!("{name}.{property}: the schema admits null"));
                    }
                }
            }
        }
    }
    offenders.into_iter().collect()
}

/// A named union can carry its own null arm while a property that uses it
/// remains required. Read that binding as part of the member's type.
fn nullable_alias(name: &str, bindings: &Path) -> bool {
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return false;
    }
    let Ok(binding) = std::fs::read_to_string(bindings.join(format!("{name}.ts"))) else {
        return false;
    };
    let declaration = format!("export type {name} = ");
    let source = without_comments(&binding);
    source
        .split_once(&declaration)
        .and_then(|(_, body)| body.trim_end().strip_suffix(';'))
        .is_some_and(|body| {
            split_top_level(body, '|')
                .iter()
                .any(|part| part.trim() == "null")
        })
}

/// Whether a TypeScript arm is the one a schema shape projects to: it has
/// every property the shape has, and each property the shape fixes to one
/// value — a union's tag — carries that value as its literal type.
fn corresponds(
    shape: &BTreeMap<String, SchemaProperty>,
    members: &BTreeMap<String, TypeScriptMember>,
) -> bool {
    shape.iter().all(|(property, stated)| {
        members.get(property.as_str()).is_some_and(|member| {
            stated
                .literal
                .as_ref()
                .is_none_or(|literal| member.ty == *literal)
        })
    })
}

/// The object shapes a definition describes: its own properties, or each
/// variant's where it is a union of objects.
fn object_shapes(
    definition: &Value,
    definitions: &serde_json::Map<String, Value>,
) -> Vec<BTreeMap<String, SchemaProperty>> {
    if let Some(properties) = definition.get("properties").and_then(Value::as_object) {
        return vec![shape(definition, properties, definitions)];
    }
    ["oneOf", "anyOf"]
        .iter()
        .filter_map(|key| definition.get(*key).and_then(Value::as_array))
        .flatten()
        .filter_map(|variant| {
            let properties = variant.get("properties").and_then(Value::as_object)?;
            Some(shape(variant, properties, definitions))
        })
        .collect()
}

fn shape(
    object: &Value,
    properties: &serde_json::Map<String, Value>,
    definitions: &serde_json::Map<String, Value>,
) -> BTreeMap<String, SchemaProperty> {
    let required: BTreeSet<&str> = object
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    properties
        .iter()
        .map(|(name, schema)| {
            (
                name.clone(),
                SchemaProperty {
                    required: required.contains(name.as_str()),
                    nullable: admits_null(schema, definitions, 0),
                    any_json: unconstrained(schema),
                    literal: single_value(schema).map(Value::to_string),
                },
            )
        })
        .collect()
}

/// The one value a schema allows, where it allows exactly one.
fn single_value(schema: &Value) -> Option<&Value> {
    let object = schema.as_object()?;
    if let Some(value) = object.get("const") {
        return Some(value);
    }
    match object.get("enum").and_then(Value::as_array)?.as_slice() {
        [value] => Some(value),
        _ => None,
    }
}

/// Whether a schema places no constraint on the value it accepts.
fn unconstrained(schema: &Value) -> bool {
    match schema.as_object() {
        Some(object) => !CONSTRAINTS.iter().any(|key| object.contains_key(*key)),
        None => schema == &Value::Bool(true),
    }
}

/// The keywords that narrow what a schema accepts.
const CONSTRAINTS: [&str; 8] = [
    "type", "$ref", "anyOf", "oneOf", "allOf", "const", "enum", "not",
];

/// Whether a schema accepts JSON null.
fn admits_null(schema: &Value, definitions: &serde_json::Map<String, Value>, depth: usize) -> bool {
    if depth > 16 {
        return false;
    }
    let Some(object) = schema.as_object() else {
        return schema == &Value::Bool(true);
    };
    if unconstrained(schema) {
        return true;
    }
    match object.get("type") {
        Some(Value::String(kind)) if kind == "null" => return true,
        Some(Value::Array(kinds)) if kinds.iter().any(|kind| kind == "null") => return true,
        _ => {}
    }
    if object.get("const") == Some(&Value::Null) {
        return true;
    }
    if let Some(values) = object.get("enum").and_then(Value::as_array)
        && values.contains(&Value::Null)
    {
        return true;
    }
    if ["anyOf", "oneOf"]
        .iter()
        .filter_map(|key| object.get(*key).and_then(Value::as_array))
        .flatten()
        .any(|branch| admits_null(branch, definitions, depth + 1))
    {
        return true;
    }
    if let Some(target) = object
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|reference| reference.strip_prefix("#/$defs/"))
        .and_then(|name| definitions.get(name))
    {
        return admits_null(target, definitions, depth + 1);
    }
    false
}

/// The object literals a binding's `export type Name = …;` is a union of,
/// each as its members by name; `None` when the binding is not of that form.
fn typescript_alternatives(
    binding: &str,
    name: &str,
) -> Option<Vec<BTreeMap<String, TypeScriptMember>>> {
    let source = without_comments(binding);
    let declaration = format!("export type {name} = ");
    let start = source.find(&declaration)? + declaration.len();
    let body = source[start..].trim_end().strip_suffix(';')?;
    let alternatives = split_top_level(body, '|')
        .into_iter()
        .filter_map(|alternative| {
            // An arm may intersect its own literal with a named type, as a
            // tagged arm wrapping a struct does: `{ "kind": "x" } & Inner`.
            // The literal's members are this arm's; the named type's are
            // held to its own schema definition.
            let literals = split_top_level(alternative, '&')
                .into_iter()
                .filter_map(|part| {
                    let part = part.trim();
                    Some(object_members(part.strip_prefix('{')?.strip_suffix('}')?))
                })
                .collect::<Vec<_>>();
            (!literals.is_empty()).then(|| literals.into_iter().flatten().collect())
        })
        .collect::<Vec<_>>();
    (!alternatives.is_empty()).then_some(alternatives)
}

fn object_members(inner: &str) -> BTreeMap<String, TypeScriptMember> {
    split_top_level(inner, ',')
        .into_iter()
        .filter_map(|member| {
            let (name, ty) = member.split_once(':')?;
            let name = name.trim();
            let (name, optional) = match name.strip_suffix('?') {
                Some(name) => (name, true),
                None => (name, false),
            };
            let name = name.trim_matches('"');
            let parts = split_top_level(ty, '|');
            let any_json = parts
                .iter()
                .any(|part| matches!(part.trim(), "unknown" | "any"));
            let nullable = any_json || parts.iter().any(|part| part.trim() == "null");
            Some((
                name.to_owned(),
                TypeScriptMember {
                    optional,
                    nullable,
                    any_json,
                    ty: ty.trim().to_owned(),
                },
            ))
        })
        .collect()
}

/// `text` split on `separator` wherever it is outside brackets and quotes.
fn split_top_level(text: &str, separator: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut quoted = false;
    let mut start = 0;
    for (index, c) in text.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '{' | '[' | '(' | '<' if !quoted => depth += 1,
            '}' | ']' | ')' | '>' if !quoted => depth -= 1,
            c if c == separator && depth == 0 && !quoted => {
                parts.push(&text[start..index]);
                start = index + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .collect()
}

fn without_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        rest = rest[start..]
            .find("*/")
            .map_or("", |end| &rest[start + end + 2..]);
    }
    out.push_str(rest);
    out.lines()
        .filter(|line| !line.trim_start().starts_with("//") && !line.starts_with("import "))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The disagreements one schema definition and its binding have, compared
    /// in a directory of their own named by `case`.
    fn disagreements_for(case: &str, schema: Value, binding: &str) -> Vec<String> {
        let directory = std::env::temp_dir().join(format!(
            "swage-ts-against-schema-{}-{case}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("Probe.ts"), binding).unwrap();
        let found = disagreements(
            &[serde_json::json!({ "$defs": { "Probe": schema } })],
            &directory,
        );
        std::fs::remove_dir_all(&directory).unwrap();
        found
    }

    #[test]
    fn a_union_arm_is_compared_with_the_typescript_arm_of_its_own_tag() {
        let schema = serde_json::json!({ "oneOf": [
            { "type": "object", "required": ["kind", "value"], "properties": {
                "kind": { "type": "string", "const": "a" }, "value": { "type": "string" } } },
            { "type": "object", "required": ["kind"], "properties": {
                "kind": { "type": "string", "const": "b" }, "value": { "type": ["string", "null"] } } },
        ] });
        let found = disagreements_for(
            "tagged",
            schema,
            r#"export type Probe = { "kind": "a", value: string | null, } | { "kind": "b", value: string, };"#,
        );
        assert_eq!(
            found,
            vec![
                "Probe.value: the schema admits null".to_owned(),
                "Probe.value: the schema lets a producer leave it out".to_owned(),
            ]
        );
    }

    #[test]
    fn a_free_form_property_must_accept_any_json() {
        let schema = serde_json::json!({ "type": "object", "required": ["result"],
            "properties": { "result": true } });
        assert_eq!(
            disagreements_for(
                "narrowed",
                schema.clone(),
                "export type Probe = { result: Record<string, unknown>, };"
            ),
            vec![
                "Probe.result: the schema accepts any JSON value".to_owned(),
                "Probe.result: the schema admits null".to_owned(),
            ]
        );
        assert!(
            disagreements_for("any", schema, "export type Probe = { result: unknown, };")
                .is_empty()
        );
    }
}
