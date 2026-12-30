//! A small definition usually costs less than another model round. For a
//! large one, start with the selector and its choices. Only narrow a schema
//! where the tool declares which fields belong to an operation.

use serde_json::{Value, json};
use swage_context::tool_discovery::{self as words, HELP_TOOL};
use swage_core::ToolError;
use swage_tool::{dispatch::ToolDispatcher, operation};

use crate::tool::{resource, schedule};

pub(super) async fn describe(
    view: &ToolDispatcher,
    definition: &Value,
    request: &Value,
) -> Result<Value, ToolError> {
    let name = definition["name"].as_str().expect("registered name");
    let whole = || json!({"tool":name, "description":definition["description"], "arguments_schema":definition["parameters"]});
    let schema = &definition["parameters"];
    let Some((selector, choices)) = ["action", "operation"].into_iter().find_map(|key| {
        let choices = schema["properties"][key]["enum"].as_array()?;
        let names = choices
            .iter()
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>()?;
        (!names.is_empty()).then_some((key, names))
    }) else {
        return Ok(whole());
    };
    if request["whole"] == true {
        return Ok(whole());
    }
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
    } else if name == schedule::SCHEDULE_TOOL {
        schedule::select_action(&mut answer["arguments_schema"], part);
    }
    let args = &mut answer["arguments_schema"];
    let tool = view.registry().called(name)?;
    if selector == "action"
        && let Some(ignored) = tool.ignored_arguments().iter().find(|a| a.action == part)
        && let Some(fields) = args["properties"].as_object_mut()
    {
        for key in ignored.arguments {
            fields.remove(*key);
        }
    }
    for keyword in ["oneOf", "anyOf"] {
        if let Some(branches) = args.get_mut(keyword).and_then(Value::as_array_mut) {
            branches.retain(|branch| {
                let rule = &branch["properties"][selector];
                rule.get("const").is_none_or(|value| value == part)
                    && rule["enum"]
                        .as_array()
                        .is_none_or(|values| values.iter().any(|value| value == part))
            });
        }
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
