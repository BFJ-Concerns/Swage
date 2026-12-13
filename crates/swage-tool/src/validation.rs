//! JSON schema validation for tool parameters.
//!
//! A small hand-rolled pass gives stable, friendly errors for the common cases,
//! then the `jsonschema` validator enforces the full tool contract. Provider
//! adapters may project schemas down to a stricter portable subset, so local
//! execution must remain the authoritative validator for richer JSON Schema.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use jsonschema::error::ValidationErrorKind;
use serde_json::Value;
use swage_core::ToolError;

/// Validate `params` against `schema` for the named tool.
///
/// Checks:
/// - Required fields are present.
/// - Each field whose schema declares a `type` matches that type.
/// - Nested object schemas are validated recursively via `properties`.
/// - Full JSON Schema constraints are enforced after the friendly subset pass.
///
/// Returns `ToolError::InvalidParameters` on the first failure found, with a
/// message that names the failing field and explains the violation.
pub fn validate_tool_schema(
    tool_name: &str,
    schema: &Value,
    params: &Value,
) -> Result<(), ToolError> {
    ValidatorCache::default().validate(tool_name, schema, params, None)
}

/// One compiled schema per invoked tool, scoped to the dispatcher. A tool
/// may vary its parameters, so a name alone cannot identify the validator.
#[derive(Default)]
pub(crate) struct ValidatorCache {
    entries: Mutex<HashMap<String, (Value, Arc<jsonschema::Validator>)>>,
}

impl ValidatorCache {
    fn validator(
        &self,
        tool_name: &str,
        schema: &Value,
    ) -> Result<Arc<jsonschema::Validator>, ToolError> {
        if let Some((cached, validator)) =
            self.entries.lock().expect("validator cache").get(tool_name)
            && cached == schema
        {
            return Ok(Arc::clone(validator));
        }
        let validator = Arc::new(swage_core::json_schema_validator(schema).map_err(|error| {
            invalid(
                tool_name,
                format!("tool parameter schema is invalid: {error}"),
            )
        })?);
        self.entries
            .lock()
            .expect("validator cache")
            .insert(tool_name.into(), (schema.clone(), Arc::clone(&validator)));
        Ok(validator)
    }

    pub(crate) fn validate(
        &self,
        tool_name: &str,
        schema: &Value,
        params: &Value,
        declared_action: Option<&str>,
    ) -> Result<(), ToolError> {
        validate_object(tool_name, schema, params, "")?;
        let validator = self.validator(tool_name, schema)?;
        validator.validate(params).map_err(|error| {
            // Built-ins that ask about the whole tool can still have action branches.
            let action_argument = declared_action.unwrap_or("action");
            let error = action_branch_error(schema, &error, action_argument).unwrap_or(&error);
            let detail = missing_alternatives(error).unwrap_or_else(|| error.to_string());
            invalid(tool_name, format!("schema validation failed: {detail}"))
        })
    }
}

/// Keep the full validator authoritative and use its branch diagnostics
/// only when the action identifies exactly one of the failed alternatives.
fn action_branch_error<'a>(
    schema: &Value,
    error: &'a jsonschema::ValidationError<'_>,
    argument: &str,
) -> Option<&'a jsonschema::ValidationError<'a>> {
    if !error.instance_path().as_str().is_empty() {
        return None;
    }
    let ValidationErrorKind::OneOfNotValid { context } = error.kind() else {
        return None;
    };
    let action = error.instance().get(argument)?.as_str()?;
    let branches = schema.pointer(error.schema_path().as_str())?.as_array()?;
    let mut matching = branches.iter().zip(context).filter(|(branch, _)| {
        let constraint = &branch["properties"][argument];
        constraint["const"].as_str() == Some(action)
            || constraint["enum"]
                .as_array()
                .is_some_and(|values| values.iter().any(|value| value.as_str() == Some(action)))
    });
    let (_, errors) = matching.next()?;
    if matching.next().is_some() {
        return None;
    }
    errors
        .iter()
        .find(|error| matches!(error.kind(), ValidationErrorKind::Required { .. }))
        .or_else(|| {
            errors
                .iter()
                .find(|error| missing_alternatives(error).is_some())
        })
        .or_else(|| errors.first())
}

fn missing_alternatives(error: &jsonschema::ValidationError<'_>) -> Option<String> {
    let ValidationErrorKind::AnyOf { context } = error.kind() else {
        return None;
    };
    let mut alternatives = Vec::new();
    for branch in context {
        let fields = branch
            .iter()
            .map(|failure| match failure.kind() {
                ValidationErrorKind::Required { property }
                    if failure.instance_path() == error.instance_path() =>
                {
                    Some(property.to_string())
                }
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        if fields.is_empty() {
            return None;
        }
        alternatives.push(fields.join(" and "));
    }
    (!alternatives.is_empty())
        .then(|| format!("missing required arguments: {}", alternatives.join(" or ")))
}

/// Recursive worker — `path` is the dot-separated field path for error messages.
fn validate_object(
    tool_name: &str,
    schema: &Value,
    value: &Value,
    path: &str,
) -> Result<(), ToolError> {
    // --- Required field check ---
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for req in required {
            let field_name = req.as_str().unwrap_or("");
            let field_path = join_path(path, field_name);

            let present = value
                .as_object()
                .map(|obj| obj.contains_key(field_name))
                .unwrap_or(false);

            if !present {
                return Err(invalid(
                    tool_name,
                    format!("missing required field '{field_path}'"),
                ));
            }
        }
    }

    // --- Per-property validation ---
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (field_name, field_schema) in properties {
            let field_path = join_path(path, field_name);

            // Retrieve the value for this field; absent optional fields are fine.
            let field_value = match value.get(field_name) {
                Some(v) => v,
                None => continue,
            };

            // Type check if "type" is declared.
            if let Some(declared_type) = field_schema.get("type").and_then(Value::as_str) {
                check_type(tool_name, declared_type, field_value, &field_path)?;
            }

            // Recurse into nested objects.
            if field_value.is_object()
                && (field_schema.get("properties").is_some()
                    || field_schema.get("required").is_some())
            {
                validate_object(tool_name, field_schema, field_value, &field_path)?;
            }
        }
    }

    Ok(())
}

/// Check that `value` matches the declared JSON Schema `type` string.
fn check_type(
    tool_name: &str,
    declared_type: &str,
    value: &Value,
    path: &str,
) -> Result<(), ToolError> {
    let type_matches = match declared_type {
        "string" => value.is_string(),
        "number" | "integer" => value.is_number(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        // Unknown type annotations are allowed through — extensibility.
        _ => true,
    };

    if !type_matches {
        let actual = json_type_name(value);
        return Err(invalid(
            tool_name,
            format!("expected {declared_type} for field '{path}', got {actual}"),
        ));
    }

    Ok(())
}

/// Return a human-readable JSON type name for error messages.
fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Build a dot-separated field path, handling the empty-root case.
fn join_path(parent: &str, field: &str) -> String {
    if parent.is_empty() {
        field.to_owned()
    } else {
        format!("{parent}.{field}")
    }
}

/// Construct `ToolError::InvalidParameters` with the given message.
fn invalid(tool_name: &str, message: impl Into<String>) -> ToolError {
    ToolError::InvalidParameters {
        name: tool_name.to_owned(),
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TOOL: &str = "test_tool";

    #[test]
    fn unchanged_schema_reuses_the_validator_and_a_changed_constraint_is_enforced() {
        let cache = ValidatorCache::default();
        let schema = json!({"type":"integer","minimum":1});
        let first = cache.validator(TOOL, &schema).unwrap();
        assert!(Arc::ptr_eq(
            &first,
            &cache.validator(TOOL, &schema).unwrap()
        ));
        cache.validate(TOOL, &schema, &json!(1), None).unwrap();
        assert!(
            cache
                .validate(
                    TOOL,
                    &json!({"type":"integer","minimum":2}),
                    &json!(1),
                    None
                )
                .is_err()
        );
        assert!(
            cache
                .validate(TOOL, &json!({"type":"unknown"}), &json!(1), None)
                .is_err()
        );
    }

    // -------------------------------------------------------------------------
    // Helpers
    // -------------------------------------------------------------------------

    fn ok(schema: Value, params: Value) {
        validate_tool_schema(TOOL, &schema, &params).expect("expected validation to pass");
    }

    fn err(schema: Value, params: Value) -> String {
        validate_tool_schema(TOOL, &schema, &params)
            .expect_err("expected validation to fail")
            .to_string()
    }

    // -------------------------------------------------------------------------
    // Required field presence
    // -------------------------------------------------------------------------

    #[test]
    fn required_field_present_passes() {
        ok(
            json!({"type": "object", "required": ["cmd"], "properties": {"cmd": {"type": "string"}}}),
            json!({"cmd": "ls"}),
        );
    }

    #[test]
    fn nullable_nested_object_accepts_null_without_applying_object_requirements() {
        ok(
            json!({
                "type": "object",
                "properties": {
                    "options": {
                        "type": ["object", "null"],
                        "required": ["mode"],
                        "properties": {"mode": {"type": "string"}}
                    }
                }
            }),
            json!({"options": null}),
        );
    }

    #[test]
    fn missing_required_field_fails_with_field_name() {
        let msg = err(
            json!({"type": "object", "required": ["cmd"], "properties": {"cmd": {"type": "string"}}}),
            json!({}),
        );
        assert!(
            msg.contains("cmd"),
            "error should name the missing field: {msg}"
        );
        assert!(msg.contains("missing"), "error should say 'missing': {msg}");
    }

    #[test]
    fn multiple_required_fields_first_missing_reported() {
        let msg = err(
            json!({"required": ["a", "b"], "properties": {
                "a": {"type": "string"},
                "b": {"type": "string"}
            }}),
            json!({}),
        );
        // The first required field missing is "a".
        assert!(
            msg.contains("'a'") || msg.contains("'b'"),
            "error should name a missing field: {msg}"
        );
    }

    // -------------------------------------------------------------------------
    // Type checking
    // -------------------------------------------------------------------------

    #[test]
    fn string_type_passes_for_string_value() {
        ok(
            json!({"properties": {"x": {"type": "string"}}}),
            json!({"x": "hello"}),
        );
    }

    #[test]
    fn string_type_fails_for_number_value() {
        let msg = err(
            json!({"properties": {"x": {"type": "string"}}}),
            json!({"x": 42}),
        );
        assert!(
            msg.contains("string"),
            "should mention expected type: {msg}"
        );
        assert!(msg.contains("'x'"), "should name the field: {msg}");
    }

    #[test]
    fn number_type_passes_for_number_value() {
        ok(
            json!({"properties": {"n": {"type": "number"}}}),
            json!({"n": 2.5}),
        );
    }

    #[test]
    fn number_type_fails_for_string_value() {
        let msg = err(
            json!({"properties": {"n": {"type": "number"}}}),
            json!({"n": "not-a-number"}),
        );
        assert!(msg.contains("number"), "{msg}");
    }

    #[test]
    fn boolean_type_passes() {
        ok(
            json!({"properties": {"flag": {"type": "boolean"}}}),
            json!({"flag": true}),
        );
    }

    #[test]
    fn boolean_type_fails_for_string() {
        let msg = err(
            json!({"properties": {"flag": {"type": "boolean"}}}),
            json!({"flag": "yes"}),
        );
        assert!(msg.contains("boolean"), "{msg}");
    }

    #[test]
    fn array_type_passes() {
        ok(
            json!({"properties": {"items": {"type": "array"}}}),
            json!({"items": [1, 2, 3]}),
        );
    }

    #[test]
    fn array_type_fails_for_object() {
        let msg = err(
            json!({"properties": {"items": {"type": "array"}}}),
            json!({"items": {"a": 1}}),
        );
        assert!(msg.contains("array"), "{msg}");
    }

    #[test]
    fn object_type_passes() {
        ok(
            json!({"properties": {"meta": {"type": "object"}}}),
            json!({"meta": {"key": "value"}}),
        );
    }

    #[test]
    fn object_type_fails_for_array() {
        let msg = err(
            json!({"properties": {"meta": {"type": "object"}}}),
            json!({"meta": [1, 2]}),
        );
        assert!(msg.contains("object"), "{msg}");
    }

    // -------------------------------------------------------------------------
    // Nested object recursion
    // -------------------------------------------------------------------------

    #[test]
    fn nested_object_required_field_enforced() {
        let schema = json!({
            "properties": {
                "options": {
                    "type": "object",
                    "required": ["timeout"],
                    "properties": {
                        "timeout": {"type": "number"}
                    }
                }
            }
        });

        // Passes when nested required field is present
        ok(schema.clone(), json!({"options": {"timeout": 30}}));

        // Fails when nested required field is missing
        let msg = err(schema, json!({"options": {}}));
        assert!(
            msg.contains("timeout"),
            "should name the nested missing field: {msg}"
        );
    }

    #[test]
    fn nested_object_type_mismatch_caught() {
        let schema = json!({
            "properties": {
                "config": {
                    "type": "object",
                    "properties": {
                        "retries": {"type": "number"}
                    }
                }
            }
        });

        let msg = err(schema, json!({"config": {"retries": "many"}}));
        assert!(msg.contains("number"), "{msg}");
        assert!(
            msg.contains("retries"),
            "should name the nested field: {msg}"
        );
    }

    // -------------------------------------------------------------------------
    // Optional fields
    // -------------------------------------------------------------------------

    #[test]
    fn optional_field_absent_passes() {
        // Declared in properties but not in required — absence is fine.
        ok(
            json!({"properties": {"optional_field": {"type": "string"}}}),
            json!({}),
        );
    }

    #[test]
    fn optional_field_present_with_wrong_type_fails() {
        let msg = err(
            json!({"properties": {"opt": {"type": "boolean"}}}),
            json!({"opt": "true"}),
        );
        assert!(msg.contains("boolean"), "{msg}");
    }

    // -------------------------------------------------------------------------
    // Empty / no-constraint schemas
    // -------------------------------------------------------------------------

    #[test]
    fn schema_with_no_constraints_passes_any_params() {
        ok(
            json!({"type": "object", "properties": {}}),
            json!({"anything": 42}),
        );
        ok(json!({}), json!({"anything": "goes"}));
    }

    #[test]
    fn full_json_schema_enforces_rich_string_constraints() {
        let msg = err(
            json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "minLength": 3,
                        "pattern": "^[a-z]+$"
                    }
                }
            }),
            json!({"query": "A"}),
        );

        assert!(msg.contains("schema validation failed"), "{msg}");
    }

    #[test]
    fn full_json_schema_enforces_conditional_constraints() {
        let schema = json!({
            "type": "object",
            "properties": {
                "mode": {"type": "string", "enum": ["fast", "deep"]},
                "depth": {"type": "integer", "minimum": 1}
            },
            "if": {
                "properties": {"mode": {"const": "deep"}},
                "required": ["mode"]
            },
            "then": {
                "required": ["depth"]
            }
        });

        ok(schema.clone(), json!({"mode": "deep", "depth": 2}));
        let msg = err(schema, json!({"mode": "deep"}));
        assert!(msg.contains("schema validation failed"), "{msg}");
        assert!(msg.contains("depth"), "{msg}");
    }

    // -------------------------------------------------------------------------
    // Error includes tool name
    // -------------------------------------------------------------------------

    #[test]
    fn one_of_reports_the_chosen_actions_missing_field() {
        let schema = json!({
            "required": ["action"],
            "properties": {"action": {"enum": ["type", "click", "select"]}},
            "oneOf": [
                {"properties": {"action": {"const": "type"}}, "required": ["text"]},
                {"properties": {"action": {"enum": ["click", "select"]}}, "required": ["ref"]}
            ]
        });
        assert!(
            err(schema.clone(), json!({"action": "type"}))
                .contains("\"text\" is a required property")
        );
        assert!(
            err(schema.clone(), json!({"action": "click"}))
                .contains("\"ref\" is a required property")
        );
        assert!(
            err(schema.clone(), json!({"action": "select"}))
                .contains("\"ref\" is a required property")
        );
        assert!(err(schema.clone(), json!({"action": "unknown"})).contains("is not one of"));
        assert!(err(schema.clone(), json!({})).contains("missing required field 'action'"));
        ok(schema, json!({"action": "type", "text": "hello"}));
    }

    #[test]
    fn an_action_in_two_branches_keeps_the_one_of_failure() {
        let schema = json!({
            "required": ["action"],
            "oneOf": [
                {"properties": {"action": {"const": "click"}}, "required": ["ref"]},
                {"properties": {"action": {"enum": ["click", "select"]}}, "required": ["option"]}
            ]
        });
        let missing = err(schema.clone(), json!({"action": "click"}));
        assert!(missing.contains("'oneOf'"), "{missing}");
        ok(schema.clone(), json!({"action": "click", "ref": "e4"}));
        let ambiguous = err(
            schema,
            json!({"action": "click", "ref": "e4", "option": "first"}),
        );
        assert!(ambiguous.contains("'oneOf'"), "{ambiguous}");
    }

    #[test]
    fn error_message_includes_tool_name() {
        let err = validate_tool_schema(
            "my_custom_tool",
            &json!({"required": ["x"], "properties": {"x": {"type": "string"}}}),
            &json!({}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("my_custom_tool"), "{err}");
    }
}
