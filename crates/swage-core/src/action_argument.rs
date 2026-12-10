//! The actions a tool's parameter schema lists for the argument that names
//! what a call does.
//!
//! A tool that does several kinds of thing under one name takes one
//! argument naming the kind: `action`, with `click` or `type` in it. Such a
//! tool can name that argument to the platform, and a person is then asked
//! about each action on its own (`swage_tool::approval_subject`). The name
//! alone says where a call's action is. A schema that lists its actions
//! says what the action can be, and [`listed_actions`] is the one reading
//! of that list, so everything that needs it agrees on which schemas list
//! their actions and what they list.
//!
//! A schema lists its actions for an argument when both of these hold:
//!
//! - **The argument is a property whose `enum` is the actions**, each a
//!   non-empty string. Every call the schema accepts then names one of a
//!   closed list, a call that names anything else is refused by the schema
//!   itself, and the list can be read without a call. The empty string is
//!   no action's name: it is what a call that names no action is asked
//!   about, and an answer to that covers no action.
//! - **The argument is in the schema's `required`.** A call the schema
//!   accepts then always names its action.
//!
//! Both are read at the schema's top level, where a reduced form of the
//! schema still carries them. A schema may narrow further beneath, such as
//! a `oneOf` that picks each action's own required arguments; nothing
//! beneath is read here.
//!
//! ```json
//! {
//!   "type": "object",
//!   "properties": {
//!     "action": { "type": "string", "enum": ["click", "type"] },
//!     "ref": { "type": "string" }
//!   },
//!   "required": ["action", "ref"]
//! }
//! ```
//!
//! Who holds a tool to this: a plugin's manifest, which may declare a
//! tool's action argument only where the tool's schema lists its actions
//! (`swage_plugin::manifest::ToolDeclaration::action_argument`). A built-in
//! tool declares its argument in code and is read with the same function
//! wherever its listed actions are wanted.

use serde_json::Value;

/// Why a schema does not list its actions for an argument. Each message
/// names the argument and says what the schema needs, for whoever wrote the
/// schema to act on.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ActionArgumentError {
    /// The schema's `properties` has no entry for the argument.
    #[error(
        "action argument '{0}' is not one of the parameters: declare it under the schema's `properties`"
    )]
    Undeclared(String),
    /// The argument's schema has no `enum`, an empty one, or one holding
    /// something other than a non-empty string.
    #[error(
        "action argument '{0}' must list its actions: give it an `enum` of the action names, each a non-empty string"
    )]
    Unlisted(String),
    /// The schema's `required` does not hold the argument.
    #[error(
        "action argument '{0}' must be required, so that every call names its action: add it to the schema's `required`"
    )]
    Optional(String),
}

/// The actions `schema` lists for `argument`, in the order it lists them,
/// or why it does not list them. The module documentation has the two
/// conditions and what each is for.
pub fn listed_actions<'schema>(
    schema: &'schema Value,
    argument: &str,
) -> Result<Vec<&'schema str>, ActionArgumentError> {
    let property = schema
        .get("properties")
        .and_then(|properties| properties.get(argument))
        .ok_or_else(|| ActionArgumentError::Undeclared(argument.to_owned()))?;
    let actions = property
        .get("enum")
        .and_then(Value::as_array)
        .filter(|listed| !listed.is_empty())
        .and_then(|listed| {
            listed
                .iter()
                .map(|action| action.as_str().filter(|name| !name.is_empty()))
                .collect::<Option<Vec<_>>>()
        })
        .ok_or_else(|| ActionArgumentError::Unlisted(argument.to_owned()))?;
    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .is_some_and(|required| required.iter().any(|name| name.as_str() == Some(argument)));
    if !required {
        return Err(ActionArgumentError::Optional(argument.to_owned()));
    }
    Ok(actions)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn page_act() -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["click", "type"] },
                "ref": { "type": "string" }
            },
            "required": ["action", "ref"],
            "oneOf": [
                { "properties": { "action": { "const": "click" } } },
                { "properties": { "action": { "const": "type" } }, "required": ["text"] }
            ]
        })
    }

    #[test]
    fn a_required_enum_of_names_is_the_list_of_actions() {
        assert_eq!(
            listed_actions(&page_act(), "action"),
            Ok(vec!["click", "type"])
        );
    }

    #[test]
    fn an_argument_the_schema_does_not_declare_lists_nothing() {
        assert_eq!(
            listed_actions(&page_act(), "mode"),
            Err(ActionArgumentError::Undeclared("mode".into()))
        );
        assert_eq!(
            listed_actions(&json!({ "type": "object" }), "action"),
            Err(ActionArgumentError::Undeclared("action".into()))
        );
    }

    #[test]
    fn actions_are_listed_only_by_an_enum_of_non_empty_strings() {
        for property in [
            json!({ "type": "string" }),
            json!({ "enum": [] }),
            json!({ "enum": ["click", ""] }),
            json!({ "enum": ["click", 3] }),
            json!({ "const": "click" }),
        ] {
            let mut schema = page_act();
            schema["properties"]["action"] = property.clone();
            assert_eq!(
                listed_actions(&schema, "action"),
                Err(ActionArgumentError::Unlisted("action".into())),
                "{property}"
            );
        }
    }

    #[test]
    fn an_argument_a_call_may_leave_out_does_not_name_every_call_s_action() {
        let mut schema = page_act();
        schema["required"] = json!(["ref"]);
        assert_eq!(
            listed_actions(&schema, "action"),
            Err(ActionArgumentError::Optional("action".into()))
        );
        schema.as_object_mut().unwrap().remove("required");
        assert_eq!(
            listed_actions(&schema, "action"),
            Err(ActionArgumentError::Optional("action".into()))
        );
    }
}
