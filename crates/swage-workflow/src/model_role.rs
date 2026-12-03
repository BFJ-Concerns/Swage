use serde::Deserialize;
use serde_json::Value;

/// One role in a workflow's portable `meta.modelRoles` declaration.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelRole {
    /// Settings catalogue key or unique alias selected when the override is absent.
    pub default_model: String,
    /// RFC 6901 JSON Pointer into the original arguments. A present value
    /// must name a model even if the default would resolve.
    pub override_from: Option<String>,
    /// JSON Schema matched against the original arguments. Only matching
    /// roles need a binding. An omitted condition applies to every run.
    #[serde(default = "every_run")]
    pub when: Value,
}

fn every_run() -> Value {
    Value::Bool(true)
}
