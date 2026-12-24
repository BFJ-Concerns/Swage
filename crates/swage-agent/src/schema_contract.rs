//! Output schema contract override for inter-agent delegation.
//!
//! When a Delegate message includes an output schema, it overrides the target
//! agent's own `[output]` config for that delegation. The delegator defines the
//! contract, not the delegate.
//!
//! The output-validation infrastructure handles the actual validation and
//! retry loop — this module resolves which schema to use, and says to the
//! model what it asks.

use serde_json::Value;
use swage_config::OutputConfig;

use crate::event::SchemaValidationError;

/// What a model is told of the schema its reply must match.
pub fn output_requirements(schema: &Value) -> String {
    format!(
        "## Output Requirements\n\nReturn ONLY a JSON value that conforms to this JSON Schema. The schema is authoritative, including required properties and whether additional properties are allowed.\n\n{schema:#}"
    )
}

/// What a model is told when its reply did not match: how, and what
/// `requirements` ([`output_requirements`]) asked for.
pub fn output_correction(errors: &[SchemaValidationError], requirements: &str) -> String {
    let errors = errors
        .iter()
        .map(|error| {
            if error.path.is_empty() {
                format!("- {}", error.message)
            } else {
                format!("- {}: {}", error.path, error.message)
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "Your response did not match the required JSON schema. \
         Please try again, producing ONLY valid JSON that conforms \
         to the schema.\n\nValidation errors:\n{errors}\n\n{requirements}"
    )
}

/// Resolve the output schema for a delegation.
///
/// Priority order:
/// 1. Schema from the Delegate message payload (`output_schema` field).
/// 2. Target agent's own `[output]` config.
/// 3. No schema — no validation occurs.
///
/// `max_retries` follows a narrower priority: the delegate's value is only
/// used when the delegate also provides an `output_schema` (case 1). When
/// falling back to the target's own schema (case 2) or no schema (case 3),
/// `max_retries` always comes from the target config — any `max_retries`
/// in the payload without an accompanying schema is intentionally ignored.
pub fn resolve_delegation_schema(
    delegate_payload: &Value,
    target_output_config: &OutputConfig,
) -> OutputConfig {
    let delegate_schema = delegate_payload.get("output_schema").cloned();
    let delegate_retries = delegate_payload
        .get("max_retries")
        .and_then(|v| v.as_u64())
        .map(|v| v as u32);

    if let Some(schema) = delegate_schema {
        // Delegate-specified schema takes precedence.
        OutputConfig {
            schema: Some(schema),
            max_retries: delegate_retries.unwrap_or(target_output_config.max_retries),
        }
    } else if let Some(ref target_schema) = target_output_config.schema {
        // Fall back to target's own config.
        OutputConfig {
            schema: Some(target_schema.clone()),
            max_retries: target_output_config.max_retries,
        }
    } else {
        // Neither specifies a schema — no validation.
        OutputConfig {
            schema: None,
            max_retries: target_output_config.max_retries,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn target_config_with_schema() -> OutputConfig {
        OutputConfig {
            schema: Some(json!({"type": "object", "properties": {"x": {"type": "number"}}})),
            max_retries: 3,
        }
    }

    fn target_config_no_schema() -> OutputConfig {
        OutputConfig {
            schema: None,
            max_retries: 3,
        }
    }

    #[test]
    fn delegate_schema_overrides_target() {
        let delegate_schema = json!({"type": "object", "required": ["answer"]});
        let payload = json!({"output_schema": delegate_schema, "task": "work"});

        let result = resolve_delegation_schema(&payload, &target_config_with_schema());
        assert_eq!(result.schema.unwrap(), delegate_schema);
        assert_eq!(result.max_retries, 3); // Falls back to target's retries.
    }

    #[test]
    fn delegate_retries_override_target() {
        let payload = json!({
            "output_schema": {"type": "string"},
            "max_retries": 5,
        });

        let result = resolve_delegation_schema(&payload, &target_config_with_schema());
        assert_eq!(result.max_retries, 5);
    }

    #[test]
    fn no_delegate_schema_falls_back_to_target() {
        let payload = json!({"task": "work"});
        let result = resolve_delegation_schema(&payload, &target_config_with_schema());
        assert!(result.schema.is_some());
        assert_eq!(result.max_retries, 3);
    }

    #[test]
    fn neither_has_schema_returns_none() {
        let payload = json!({"task": "work"});
        let result = resolve_delegation_schema(&payload, &target_config_no_schema());
        assert!(result.schema.is_none());
    }
}
