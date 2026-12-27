//! What a merge patch over the Settings document can name. Laying a patch
//! over a document takes any name, and reading the result back drops a name
//! some of its types do not know, so a misspelt setting would be lost
//! without a word. The document's own schema says which names it has, and
//! which of them belong to different choices of one setting.

use std::sync::LazyLock;

use serde_json::{Map, Value};

use super::settings::SaveSettingsRequest;

/// The path of the first name in `change` that the Settings document
/// ([`SaveSettingsRequest`]) has no place for, part by part; `None` where
/// it has a place for every one. A value of the wrong type is no part of
/// this: reading the changed document says what is wrong with it.
pub fn name_without_a_setting(change: &Map<String, Value>) -> Option<Vec<String>> {
    unknown_in_object(&DOCUMENT, &DOCUMENT, change)
}

/// Runtime settings edited by membership. A bundle's name is arbitrary,
/// so its members use the enclosing field's name. Other lists are values.
pub fn edits_members(field: &str) -> bool {
    matches!(
        field,
        "allow" | "deny" | "bundles" | "allow_hosts" | "old_servers" | "accepted_schemes"
    )
}

/// Carry the additions and removals of a runtime picker onto the list
/// held now. Keep its order and append new choices in the order picked.
pub fn edited_choices<T: Clone + PartialEq>(read: &[T], edited: &[T], held: &[T]) -> Vec<T> {
    if held == read {
        return edited.to_vec();
    }
    let mut result: Vec<_> = held
        .iter()
        .filter(|item| !read.contains(item) || edited.contains(item))
        .cloned()
        .collect();
    for item in edited {
        if !read.contains(item) && !result.contains(item) {
            result.push(item.clone());
        }
    }
    result
}

/// Lay `change` over `document`, a Settings document, as a JSON merge patch
/// (RFC 7396) does, but for a setting that is one of several choices, such
/// as a compaction threshold in tokens or in messages. A plain merge patch
/// would keep the fields of the choice the document held beside those of
/// the one `change` names, and no setting is both, so the fields only the
/// earlier choice has go.
pub fn lay_over(document: &mut Value, change: Map<String, Value>) {
    merge(&DOCUMENT, &[&DOCUMENT], document, Value::Object(change));
}

static DOCUMENT: LazyLock<Value> =
    LazyLock::new(|| schemars::schema_for!(SaveSettingsRequest).to_value());

/// Merge `patch` into `target`, whose value any of `schemas` describes.
fn merge(root: &Value, schemas: &[&Value], target: &mut Value, patch: Value) {
    let Value::Object(patch) = patch else {
        *target = patch;
        return;
    };
    let mut offered = Vec::new();
    for schema in schemas {
        alternatives(root, schema, &mut offered);
    }
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    let fields = target.as_object_mut().expect("made an object above");
    for choices in offered
        .iter()
        .filter_map(|schema| schema["oneOf"].as_array())
    {
        drop_the_other_choices(choices, fields, &patch);
    }
    for (key, value) in patch {
        if value.is_null() {
            fields.remove(&key);
        } else {
            let places: Vec<&Value> = offered
                .iter()
                .filter_map(|schema| place_for(schema, &key))
                .collect();
            merge(
                root,
                &places,
                fields.entry(key).or_insert(Value::Null),
                value,
            );
        }
    }
}

/// Take from `fields` what belongs to none of the `choices` that `patch`
/// can be naming. A patch that fits no choice takes nothing away, and
/// reading the result back says what is wrong with it.
fn drop_the_other_choices(
    choices: &[Value],
    fields: &mut Map<String, Value>,
    patch: &Map<String, Value>,
) {
    let named: Vec<&Value> = choices
        .iter()
        .filter(|choice| {
            patch
                .iter()
                .filter(|(_, value)| !value.is_null())
                .all(|(key, value)| match place_for(choice, key) {
                    Some(place) => place.get("const").is_none_or(|only| only == value),
                    None => false,
                })
        })
        .collect();
    if !named.is_empty() {
        fields.retain(|key, _| {
            named.iter().any(|choice| place_for(choice, key).is_some())
                || !choices
                    .iter()
                    .any(|choice| place_for(choice, key).is_some())
        });
    }
}

/// What `schema` itself says of its field `name`.
fn place_for<'a>(schema: &'a Value, name: &str) -> Option<&'a Value> {
    schema["properties"].get(name).or_else(|| {
        schema
            .get("additionalProperties")
            .filter(|entry| **entry != Value::Bool(false))
    })
}

/// The keywords by which a schema says what a value may be. One carrying
/// none of them takes any value.
const CONSTRAINTS: [&str; 10] = [
    "$ref",
    "type",
    "properties",
    "additionalProperties",
    "items",
    "anyOf",
    "oneOf",
    "allOf",
    "enum",
    "const",
];

/// Every schema `schema` offers a value: itself, what it refers to in
/// `root`, and each of its alternatives.
fn alternatives<'a>(root: &'a Value, schema: &'a Value, found: &mut Vec<&'a Value>) {
    found.push(schema);
    let referred = schema
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|reference| root.pointer(reference.strip_prefix('#')?));
    if let Some(referred) = referred {
        alternatives(root, referred, found);
    }
    for keyword in ["anyOf", "oneOf", "allOf"] {
        for alternative in schema[keyword].as_array().into_iter().flatten() {
            alternatives(root, alternative, found);
        }
    }
}

fn takes_any_object(schema: &Value) -> bool {
    match schema {
        Value::Bool(any) => *any,
        Value::Object(keywords) => {
            !CONSTRAINTS
                .iter()
                .any(|keyword| keywords.contains_key(*keyword))
                || (keywords.get("type").is_some_and(|kind| kind == "object")
                    && ![
                        "properties",
                        "additionalProperties",
                        "oneOf",
                        "anyOf",
                        "allOf",
                    ]
                    .iter()
                    .any(|keyword| keywords.contains_key(*keyword)))
        }
        _ => false,
    }
}

fn unknown_in(root: &Value, schema: &Value, value: &Value) -> Option<Vec<String>> {
    match value {
        Value::Object(fields) => unknown_in_object(root, schema, fields),
        Value::Array(entries) => {
            let mut offered = Vec::new();
            alternatives(root, schema, &mut offered);
            let entry_schemas: Vec<&Value> = offered
                .iter()
                .filter_map(|schema| schema.get("items"))
                .collect();
            entries.iter().enumerate().find_map(|(index, entry)| {
                unknown_in_every(root, &entry_schemas, &index.to_string(), entry)
            })
        }
        _ => None,
    }
}

fn unknown_in_object(
    root: &Value,
    schema: &Value,
    fields: &Map<String, Value>,
) -> Option<Vec<String>> {
    let mut offered = Vec::new();
    alternatives(root, schema, &mut offered);
    if offered.iter().any(|schema| takes_any_object(schema)) {
        return None;
    }
    let objects: Vec<&Value> = offered
        .into_iter()
        .filter(|schema| {
            schema.get("properties").is_some() || schema.get("additionalProperties").is_some()
        })
        .collect();
    if objects.is_empty() {
        // An object where another type belongs, which reading it back says.
        return None;
    }
    fields.iter().find_map(|(name, value)| {
        let places: Vec<&Value> = objects
            .iter()
            .filter_map(|schema| place_for(schema, name))
            .collect();
        if places.is_empty() {
            return Some(vec![name.clone()]);
        }
        unknown_in_every(root, &places, name, value)
    })
}

/// The path from `name` to what `value` names that none of `schemas` has a
/// place for.
fn unknown_in_every(
    root: &Value,
    schemas: &[&Value],
    name: &str,
    value: &Value,
) -> Option<Vec<String>> {
    let mut unknown = None;
    for schema in schemas {
        unknown = Some(unknown_in(root, schema, value)?);
    }
    unknown.map(|below| std::iter::once(name.to_owned()).chain(below).collect())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn unknown(change: Value) -> Option<String> {
        name_without_a_setting(change.as_object().unwrap()).map(|path| path.join("."))
    }

    #[test]
    fn every_name_the_document_has_is_taken() {
        for change in [
            json!({"sessions": {"archive_after_days": 30}}),
            json!({"sessions": null}),
            json!({"default_model": "local:fast", "light_model": null}),
            json!({"providers": {"local": {
                "protocol": "openai", "base_url": "https://models.example/v1", "api_key": "a key",
            }, "gone": null}}),
            json!({"models": {"local:fast": {"capabilities": {
                "effort": {"control": "levels", "levels": ["low"], "can_disable": true},
            }}}}),
            json!({"context": {"compaction_threshold": {"tokens": 9000}}}),
            json!({"generation_presets": {"careful": {"temperature": 0.2, "metadata": {"a": 1}}}}),
            json!({"tools": {"bundles": {"mine": ["shell"]}, "search": {"base_url": "https://s.example"}}}),
            json!({"display": {"theme": "dark"}}),
        ] {
            assert_eq!(unknown(change.clone()), None, "{change}");
        }
    }

    #[test]
    fn a_name_the_document_has_no_place_for_is_found_wherever_it_is() {
        for (change, path) in [
            (json!({"sandbox": {"mode": "off"}}), "sandbox"),
            (json!({"sesions": null}), "sesions"),
            (
                json!({"sessions": {"archive_days": 30}}),
                "sessions.archive_days",
            ),
            (
                json!({"providers": {"local": {"base_ur": "https://models.example/v1"}}}),
                "providers.local.base_ur",
            ),
            (
                json!({"providers": {"local": {"has_credential": true}}}),
                "providers.local.has_credential",
            ),
            (
                json!({"models": {"local:fast": {"context_windows": 9000}}}),
                "models.local:fast.context_windows",
            ),
            (
                json!({"models": {"local:fast": {"capabilities": {
                    "effort": {"control": "levels", "level": ["low"]},
                }}}}),
                "models.local:fast.capabilities.effort.level",
            ),
        ] {
            assert_eq!(unknown(change).as_deref(), Some(path));
        }
    }

    fn laid_over(mut document: Value, change: Value) -> Value {
        let Value::Object(change) = change else {
            unreachable!("a change is an object")
        };
        lay_over(&mut document, change);
        document
    }

    #[test]
    fn a_change_merges_as_a_merge_patch_does() {
        assert_eq!(
            laid_over(
                json!({"sessions": {"archive_after_days": 7, "other": 1}, "light_model": "a",
                       "providers": {"kept": {"protocol": "openai"}}}),
                json!({"sessions": {"archive_after_days": 30}, "light_model": null,
                       "providers": {"added": {"protocol": "anthropic"}}}),
            ),
            json!({"sessions": {"archive_after_days": 30, "other": 1},
                   "providers": {"kept": {"protocol": "openai"},
                                 "added": {"protocol": "anthropic"}}}),
        );
    }

    #[test]
    fn a_setting_changed_to_another_of_its_choices_keeps_nothing_of_the_first() {
        for (held, named, left) in [
            (
                json!({"messages": 40}),
                json!({"tokens": 9000}),
                json!({"tokens": 9000}),
            ),
            (
                json!({"tokens": 9000}),
                json!({"messages": 40}),
                json!({"messages": 40}),
            ),
            (
                json!({"tokens": 9000}),
                json!({"tokens": null, "messages": 40}),
                json!({"messages": 40}),
            ),
            (
                Value::Null,
                json!({"tokens": 9000}),
                json!({"tokens": 9000}),
            ),
        ] {
            assert_eq!(
                laid_over(
                    json!({"context": {"compaction_threshold": held, "kept": 1}}),
                    json!({"context": {"compaction_threshold": named}}),
                ),
                json!({"context": {"compaction_threshold": left, "kept": 1}}),
            );
        }

        let effort = |held: Value, named: Value| {
            let model = |effort| json!({"models": {"m": {"capabilities": {"effort": effort}}}});
            laid_over(model(held), model(named))["models"]["m"]["capabilities"]["effort"].take()
        };
        let levels = json!({"control": "levels", "levels": ["low"], "can_disable": true});
        assert_eq!(
            effort(
                levels.clone(),
                json!({"control": "budget", "min_tokens": 1, "max_tokens": 9}),
            ),
            json!({"control": "budget", "min_tokens": 1, "max_tokens": 9, "can_disable": true}),
        );
        assert_eq!(
            effort(levels, json!({"levels": ["high"]})),
            json!({"control": "levels", "levels": ["high"], "can_disable": true}),
        );
    }

    #[test]
    fn a_value_of_the_wrong_type_is_left_to_the_document() {
        assert_eq!(unknown(json!({"default_model": {"name": "fast"}})), None);
        assert_eq!(unknown(json!({"sessions": 3})), None);
    }
}
