//! A small definition usually costs less than another model round. For a
//! large one, start with the selector and its choices. Only narrow a schema
//! where the tool declares which fields belong to an operation.

use serde_json::{Value, json};
use swage_context::tool_discovery::{self as words, HELP_TOOL};
use swage_core::{ToolError, action_argument::listed_actions};
use swage_tool::{dispatch::ToolDispatcher, operation};

use crate::tool::resource;

pub(super) async fn describe(
    view: &ToolDispatcher,
    definition: &Value,
    request: &Value,
) -> Result<Value, ToolError> {
    let name = definition["name"].as_str().expect("registered name");
    let whole = || json!({"tool":name, "description":definition["description"], "arguments_schema":definition["parameters"]});
    let schema = &definition["parameters"];
    if request["whole"] == true {
        return Ok(whole());
    }
    let tool = view.registry().called(name)?;
    let Some((selector, choices)) = tool
        .approval_action_argument()
        .into_iter()
        .chain(["action", "operation"])
        .find_map(|key| listed_actions(schema, key).ok().map(|names| (key, names)))
    else {
        return Ok(whole());
    };
    let Some(part) = request["operation"].as_str() else {
        // Roughly 800 tokens. Below this an overview often repeats most
        // of the definition, then costs a second call to get its arguments.
        if choices.len() < 2 || definition.to_string().len() < 3000 {
            return Ok(whole());
        }
        let mut operations = Vec::new();
        for choice in choices {
            let mut operation = json!({"name":choice});
            if let Some(summary) = resource::operation_summary(name, choice) {
                operation["summary"] = json!(summary);
            }
            operations.push(operation);
        }
        let description = definition["description"].as_str().unwrap_or_default();
        let mut about = description
            .split("\n\n")
            .next()
            .unwrap_or_default()
            .to_owned();
        if let Some(summary) = schema["properties"][selector]["description"].as_str() {
            about.push('\n');
            about.push_str(summary);
        }
        return Ok(
            json!({"tool":name,"description":about,"operations":operations,"next":words::OVERVIEW_NEXT}),
        );
    };
    let invalid = || ToolError::InvalidParameters {
        name: HELP_TOOL.into(),
        message: words::no_such_operation(name, part, &choices),
    };
    if !choices.contains(&part) {
        return Err(invalid());
    }
    let mut answer = whole();
    if operation::operations(name).is_some() {
        // Several public actions can share one internal operation (e.g.
        // save and update). In that case the authorised schema above
        // supplies the branch, without guessing the internal name.
        if let Some(selected) = view.discover_operation(name, part).await {
            answer["description"] = selected["description"].clone();
            answer["arguments_schema"] = selected["parameters"].clone();
        }
    } else if let Some((description, parameters)) =
        resource::operation_definition(name, part, &definition["description"])
    {
        answer["description"] = json!(description);
        answer["arguments_schema"] = parameters;
    }
    let args = &mut answer["arguments_schema"];
    let ignored = tool.ignored_arguments().iter().find(|a| a.action == part);
    if let Some(ignored) = ignored
        && let Some(fields) = args["properties"].as_object_mut()
    {
        for key in ignored.arguments {
            fields.remove(*key);
        }
    }
    for keyword in ["oneOf", "anyOf"] {
        select_branches(args, keyword, selector, part, ignored.is_none());
    }
    args["properties"][selector]["enum"] = json!([part]);
    let required = args
        .as_object_mut()
        .expect("a schema with properties is an object")
        .entry("required")
        .or_insert_with(|| json!([]));
    if let Some(required) = required.as_array_mut()
        && !required.iter().any(|key| key == selector)
    {
        required.push(json!(selector));
    }
    answer["operation"] = json!(part);
    Ok(answer)
}

/// A branch can name local arguments in its properties, its requirements,
/// or alternatives such as "supply source or description". Fields that no
/// branch singles out belong to the tool as a whole.
fn declares(branch: &Value, field: &str) -> bool {
    branch["properties"].get(field).is_some()
        || branch["required"]
            .as_array()
            .is_some_and(|names| names.iter().any(|name| name == field))
        || ["oneOf", "anyOf", "allOf"].iter().any(|key| {
            branch[key]
                .as_array()
                .is_some_and(|children| children.iter().any(|child| declares(child, field)))
        })
}

/// Only a declaration on another branch is evidence for removing a field.
/// In the surviving constraints, even a mention is reason to keep it. A
/// name may sit under a condition, a dependency, or in a shared definition.
/// Leave the meaning of those constraints to the JSON Schema validator.
fn mentions(value: &Value, field: &str) -> bool {
    match value {
        Value::String(text) => text == field || text.strip_prefix("#/properties/") == Some(field),
        Value::Object(map) => {
            map.contains_key(field) || map.values().any(|child| mentions(child, field))
        }
        Value::Array(items) => items.iter().any(|child| mentions(child, field)),
        _ => false,
    }
}

fn select_branches(
    schema: &mut Value,
    keyword: &str,
    selector: &str,
    part: &str,
    infer_fields: bool,
) {
    let Some(branches) = schema[keyword].as_array() else {
        return;
    };
    let matches = |branch: &Value| {
        let rule = &branch["properties"][selector];
        rule.get("const").is_none_or(|value| value == part)
            && rule["enum"]
                .as_array()
                .is_none_or(|values| values.iter().any(|value| value == part))
    };
    let (selected, others): (Vec<_>, Vec<_>) = branches.iter().partition(|branch| matches(branch));
    if selected.is_empty() || others.is_empty() {
        return;
    }
    // Where the tool itself drops unused arguments, its judgement already
    // settled which fields remain. A field narrowed on one branch can
    // still be optional on another (e.g. scope on plugin installation).
    if infer_fields {
        let mut fields = schema["properties"].clone();
        fields
            .as_object_mut()
            .expect("declared selector")
            .retain(|key, _| {
                key == selector
                    || mentions(&schema["properties"], &format!("#/properties/{key}"))
                    || schema.as_object().expect("declared selector").iter().any(
                        |(name, constraint)| {
                            name != "properties" && name != keyword && mentions(constraint, key)
                        },
                    )
                    || selected.iter().any(|branch| {
                        if let Some(allowed) = branch["propertyNames"]["enum"].as_array() {
                            return allowed.iter().any(|name| name == key);
                        }
                        mentions(branch, key) || !others.iter().any(|other| declares(other, key))
                    })
            });
        schema["properties"] = fields;
    }
    let branches = schema[keyword].as_array_mut().expect("alternatives");
    branches.retain(matches);
    if let [branch] = branches.as_slice()
        && let Some(required) = branch["required"].as_array().cloned()
        && let Some(all) = schema["required"].as_array_mut()
    {
        for key in required {
            if !all.contains(&key) {
                all.push(key);
            }
        }
    }
}
