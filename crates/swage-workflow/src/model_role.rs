use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

/// One role in a workflow's portable `meta.modelRoles` declaration.
///
/// A role takes the first of these that names a model: the caller's
/// argument at `override_from`, `default_model`, and, for a role marked
/// `light_work`, the Light work model. A role none of them names a model for
/// runs where any call naming no model does: on the model of the conversation
/// that started the run, or the topic's default where none did.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelRole {
    /// Settings catalogue key or unique alias selected when the override is
    /// absent. A workflow meant for more than one installation leaves it
    /// out, since no name is in every catalogue.
    pub default_model: Option<String>,
    /// The role's work suits a small, cheap model.
    #[serde(default)]
    pub light_work: bool,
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

/// The models a run's roles were bound to at its start, as its script reads
/// them. They say what the run set out with. Which model answered a call is
/// known only once the call settles, and a script reads that from
/// `roleWork(role)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoleModels {
    /// The recorded prefix predates the role option and answer attribution.
    pub predates_role_work: bool,
    /// Each applicable role's catalogue key, or `None` for a role that names
    /// no model: what `workerModel(role)` returns.
    pub keys: BTreeMap<String, Option<String>>,
    /// The vendor family of the model each role runs on, where it is known:
    /// what `workerFamily(role)` returns.
    pub families: BTreeMap<String, String>,
    /// Every name the host gives a vendor family: what `isModelFamily(word)`
    /// answers from, so a script handed a family as a word can tell one the
    /// host would give from any other word.
    pub family_names: Vec<String>,
}
