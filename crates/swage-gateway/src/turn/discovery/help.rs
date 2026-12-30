//! A small definition usually costs less than another model round. For a
//! large one, start with the selector and its choices. Only narrow a schema
//! where the tool declares which fields belong to an operation.

use serde_json::{Value, json};
use swage_context::tool_discovery::{self as words, HELP_TOOL};
use swage_core::{ToolError, action_argument::listed_actions};
use swage_tool::{dispatch::ToolDispatcher, operation};

use crate::tool::{agent_definition, resource, schedule, task_definition, workflow_save};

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
        let selected = view
            .discover_operation(name, part)
            .await
            .ok_or_else(invalid)?;
        answer["description"] = selected["description"].clone();
        answer["arguments_schema"] = selected["parameters"].clone();
    } else if let Some((description, parameters)) =
        resource::operation_definition(name, part, &definition["description"])
    {
        answer["description"] = json!(description);
        answer["arguments_schema"] = parameters;
    } else {
        select_fields(name, part, selector, &mut answer["arguments_schema"]);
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

/// Older built-ins with a flat schema check some arguments only in the
/// selected handler. Narrow their existing properties for help alone. In
/// particular, do not discard anything from an actual call before review.
fn select_fields(name: &str, part: &str, selector: &str, schema: &mut Value) {
    let (required, optional): (&[&str], Option<&[&str]>) = match (name, part) {
        (schedule::SCHEDULE_TOOL, _) => return schedule::select_action(schema, part),
        ("login" | "workflow_hold" | task_definition::NAME, "list") => (&[], Some(&[])),
        ("login", "ask") => (&["name", "purpose"], None),
        ("workflow_hold", "answer") => (&["hold_id", "verdict"], None),
        (agent_definition::NAME, "clear_default") => (&[], Some(&["scope"])),
        (agent_definition::NAME, "set_default" | "delete") => (&["id"], Some(&["scope"])),
        (agent_definition::NAME, "create") => {
            (&["id", "display_name", "description", "instructions"], None)
        }
        (agent_definition::NAME, "update") => (&["id"], None),
        (task_definition::NAME, "delete") => (&["id"], Some(&[])),
        (task_definition::NAME, "upsert") => (&["id", "instructions"], None),
        ("session_values", "remove") => (&["name"], Some(&[])),
        ("session_values", "set") => (&["name", "value"], None),
        ("knowledge_curate_orientation", "author") => {
            (&["title", "content", "observation_ids"], Some(&[]))
        }
        ("knowledge_curate_orientation", "supersede") => {
            (&["card_id", "replacement_card_id"], Some(&[]))
        }
        ("knowledge_curate_orientation", "retire") => (&["card_id"], Some(&[])),
        (workflow_save::WORKFLOW_SAVE_TOOL, "save") => (&["name", "source"], None),
        (workflow_save::WORKFLOW_SAVE_TOOL, "update") => {
            schema["anyOf"] = json!([{"required":["source"]},{"required":["description"]}]);
            return;
        }
        _ => return,
    };
    if let Some(optional) = optional
        && let Some(fields) = schema["properties"].as_object_mut()
    {
        fields.retain(|key, _| {
            key == selector || required.contains(&key.as_str()) || optional.contains(&key.as_str())
        });
    }
    schema["required"] = json!(required);
}

/// A branch can name local arguments in its properties, its requirements,
/// or alternatives such as "supply source or description". Fields that no
/// branch singles out belong to the tool as a whole.
fn mentions(branch: &Value, field: &str) -> bool {
    branch["properties"].get(field).is_some()
        || branch["required"]
            .as_array()
            .is_some_and(|names| names.iter().any(|name| name == field))
        || ["oneOf", "anyOf", "allOf"].iter().any(|key| {
            branch[key]
                .as_array()
                .is_some_and(|children| children.iter().any(|child| mentions(child, field)))
        })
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
                    || schema["required"]
                        .as_array()
                        .is_some_and(|names| names.iter().any(|name| name == key))
                    || selected.iter().any(|branch| {
                        if let Some(allowed) = branch["propertyNames"]["enum"].as_array() {
                            return allowed.iter().any(|name| name == key);
                        }
                        mentions(branch, key) || !others.iter().any(|other| mentions(other, key))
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
