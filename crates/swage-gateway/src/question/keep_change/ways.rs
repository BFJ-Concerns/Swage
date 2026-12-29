//! The values an agent's change of which can leave the person unanswered, as
//! they stand in a configuration, and the settings change that puts one back.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use swage_config::ResolvedConfig;
use swage_protocol::client::settings::SaveSettingsRequest;
use uuid::Uuid;

/// One value, set as one choice and put back by itself.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Way {
    /// The model that answers where no other is chosen, with whether Swage
    /// chose it.
    DefaultModel,
    /// A voice setting, by its name.
    Voice(String),
    /// Where a provider is reached and with which key. The two are one
    /// choice: a key put back beside an address it was not given for would be
    /// sent there.
    Provider(String),
    /// The provider's own model behind a model's name.
    ModelBehind(String),
    /// Whether a model is in the catalogue, and offered.
    ModelOffered(String),
    /// What answers in a conversation.
    ConversationModel(Uuid),
}

/// The fields of a provider that make up [`Way::Provider`].
const CONNECTION: [&str; 6] = [
    "protocol",
    "api",
    "adapter",
    "base_url",
    "api_key_secret_ref",
    "api_key_env",
];

/// The fields of a model that make up [`Way::ModelBehind`].
const BEHIND: [&str; 2] = ["provider_id", "model_id"];

/// The key, beside a provider's settings, that says an agent chose the address.
const AGENTS_ADDRESS: &str = "address_set_by_an_agent";

impl Way {
    /// The name the store keeps the value under.
    pub(super) fn stored(&self) -> String {
        serde_json::to_string(self).expect("a value's name serialises as JSON")
    }

    pub(super) fn read(stored: &str) -> Option<Self> {
        serde_json::from_str(stored).ok()
    }

    /// The value as `config` has it: null where it holds none. What a
    /// conversation holds is not in a configuration, and reads as null.
    pub(super) fn standing_in(&self, config: &ResolvedConfig) -> Value {
        match self {
            Self::DefaultModel => json!({
                "model": config.models.default,
                "automatic": config.models.default_is_automatic(),
                "provider": config.providers.default,
            }),
            Self::Voice(field) => json!(config.runtime.voice)
                .get(field)
                .cloned()
                .unwrap_or_default(),
            Self::Provider(id) => match config.providers.entries.get(id) {
                Some(provider) => {
                    let mut row = json!(provider);
                    row[AGENTS_ADDRESS] =
                        json!(provider.base_url.as_deref().is_some_and(|address| {
                            config
                                .agent_set_endpoints
                                .holds(&address_setting(id), address)
                        }));
                    row
                }
                None => Value::Null,
            },
            Self::ModelBehind(key) => match model_row(config, key) {
                Some(row) => only(&json!(row), &BEHIND),
                None => Value::Null,
            },
            Self::ModelOffered(key) => match model_row(config, key) {
                Some(row) => {
                    let mut row_json = json!(row);
                    row_json["aliases"] = json!(row.aliases);
                    row_json["offered"] = json!(row.offered);
                    row_json
                }
                None => Value::Null,
            },
            Self::ConversationModel(_) => Value::Null,
        }
    }

    /// Whether two readings of the value are of the same choice.
    pub(super) fn same(&self, one: &Value, other: &Value) -> bool {
        let fields: &[&str] = match self {
            Self::DefaultModel => &["model", "automatic"],
            Self::Provider(_) => &CONNECTION,
            Self::ModelOffered(_) => &["offered"],
            Self::ConversationModel(_) => &["model", "follows_default"],
            Self::Voice(_) | Self::ModelBehind(_) => return one == other,
        };
        one.is_null() == other.is_null() && fields.iter().all(|field| one[field] == other[field])
    }

    /// Whether the same model, voice or service answers either way, so that
    /// nothing is left to ask about.
    pub(super) fn answers_alike(&self, one: &Value, other: &Value) -> bool {
        match self {
            Self::DefaultModel | Self::ConversationModel(_) => one["model"] == other["model"],
            _ => self.same(one, other),
        }
    }
}

/// The setting that holds a provider's address, as the record of the
/// addresses agents set names it.
fn address_setting(provider: &str) -> String {
    format!("providers.{provider}.base_url")
}

fn model_row<'a>(
    config: &'a ResolvedConfig,
    key: &str,
) -> Option<&'a swage_config::ModelEndpointConfig> {
    config
        .models
        .every_row()
        .find_map(|(name, row)| (name == key).then_some(row))
}

/// Whether the model `key` can be chosen.
pub(super) fn is_offered(config: &ResolvedConfig, key: &str) -> bool {
    config.models.entries.contains_key(key)
}

/// `fields` of `row`, a field it lacks as null.
fn only(row: &Value, fields: &[&str]) -> Value {
    fields
        .iter()
        .map(|field| ((*field).to_owned(), row[field].clone()))
        .collect::<Map<_, _>>()
        .into()
}

/// The voice settings, each a value of its own.
pub(super) fn voice(config: &ResolvedConfig) -> Vec<Way> {
    json!(config.runtime.voice)
        .as_object()
        .into_iter()
        .flat_map(|fields| fields.keys().cloned().map(Way::Voice))
        .collect()
}

/// What an answer from the model called `name` depends on: its row in the
/// catalogue and its provider's.
pub(super) fn behind(config: &ResolvedConfig, name: &str) -> Vec<Way> {
    let key = match config.models.lookup(name) {
        Ok(Some((key, _))) => key.to_owned(),
        _ => name.to_owned(),
    };
    let Some(row) = model_row(config, &key) else {
        return Vec::new();
    };
    vec![
        Way::Provider(row.provider_id.clone()),
        Way::ModelBehind(key.clone()),
        Way::ModelOffered(key),
    ]
}

/// The values that `change`, laid over the settings, names, whatever they
/// held.
pub(crate) fn named_in(change: &Map<String, Value>) -> BTreeSet<Way> {
    let mut named = BTreeSet::new();
    for (setting, value) in change {
        let entries = value.as_object().into_iter().flatten();
        match setting.as_str() {
            "default_model" | "default_model_automatic" | "default_provider" => {
                named.insert(Way::DefaultModel);
            }
            "voice" => named.extend(entries.map(|(field, _)| Way::Voice(field.clone()))),
            "providers" => named.extend(
                entries
                    .filter(|(_, row)| {
                        row.is_null()
                            || row.get("api_key").is_some()
                            || CONNECTION.iter().any(|field| row.get(field).is_some())
                    })
                    .map(|(id, _)| Way::Provider(id.clone())),
            ),
            "models" => {
                for (key, row) in entries {
                    if row.is_null() || BEHIND.iter().any(|field| row.get(field).is_some()) {
                        named.insert(Way::ModelBehind(key.clone()));
                    }
                    if row.is_null() || row.get("offered").is_some() {
                        named.insert(Way::ModelOffered(key.clone()));
                    }
                }
            }
            _ => {}
        }
    }
    named
}

/// The values the person set on a page whose whole document is saved: what
/// they left otherwise than the page had read it. A page that says nothing of
/// what it read names nothing, and what it changed is all it set.
pub(crate) fn named_on_a_page(request: &SaveSettingsRequest) -> BTreeSet<Way> {
    let mut change = Map::new();
    if let Some(read) = &request.model_baseline {
        for (name, read, edited) in [
            (
                "default_model",
                json!([read.default_model, read.default_model_automatic]),
                json!([request.default_model, request.default_model_automatic]),
            ),
            (
                "default_provider",
                json!(read.default_provider),
                json!(request.default_provider),
            ),
            ("providers", json!(read.providers), json!(request.providers)),
            ("models", json!(read.models), json!(request.models)),
        ] {
            change.extend(edited_from(&read, &edited).map(|edits| (name.to_owned(), edits)));
        }
    }
    if let Some(read) = request
        .runtime_baseline
        .as_ref()
        .and_then(|read| read.voice.as_ref())
    {
        let edits = edited_from(&json!(read), &json!(request.runtime.voice));
        change.extend(edits.map(|edits| ("voice".to_owned(), edits)));
    }
    named_in(&change)
}

/// Where `edited` differs from `read`: the object fields that do, one that is
/// gone as null, and any other value whole.
fn edited_from(read: &Value, edited: &Value) -> Option<Value> {
    let (Some(before), Some(after)) = (read.as_object(), edited.as_object()) else {
        return (read != edited).then(|| edited.clone());
    };
    let names: BTreeSet<_> = before.keys().chain(after.keys()).collect();
    let edits: Map<_, _> = names
        .into_iter()
        .filter_map(|name| {
            let edits = edited_from(&read[name], &edited[name])?;
            Some((name.clone(), edits))
        })
        .collect();
    (!edits.is_empty()).then_some(Value::Object(edits))
}

/// A settings change that gives each of `values` back what it was, and the
/// address settings among them that an agent had chosen before.
pub(super) fn going_back(
    values: &[&super::Change],
    config: &ResolvedConfig,
) -> (Map<String, Value>, Vec<String>) {
    let mut change = json!({});
    let mut agents_addresses = Vec::new();
    for super::Change { way, was, .. } in values {
        match way {
            Way::DefaultModel => {
                change["default_model"] = was["model"].clone();
                if was["automatic"] == true {
                    change["default_model_automatic"] = json!(true);
                    if let Some(provider) = was["provider"].as_str()
                        && config.providers.entries.contains_key(provider)
                    {
                        change["default_provider"] = json!(provider);
                    }
                }
            }
            Way::Voice(field) => change["voice"][field] = was.clone(),
            Way::Provider(id) => {
                let mut row = was.clone();
                if let Some(fields) = row.as_object_mut()
                    && fields.remove(AGENTS_ADDRESS) == Some(json!(true))
                {
                    agents_addresses.push(address_setting(id));
                }
                change["providers"][id] = if was.is_null() {
                    Value::Null
                } else if config.providers.entries.contains_key(id) {
                    only(&row, &CONNECTION)
                } else {
                    row
                };
            }
            Way::ModelOffered(key) => {
                change["models"][key] = if was.is_null() || model_row(config, key).is_none() {
                    was.clone()
                } else {
                    json!({ "offered": was["offered"] })
                };
            }
            Way::ModelBehind(_) | Way::ConversationModel(_) => {}
        }
    }
    // Laid over a row put back whole, which holds what an agent made of it.
    for super::Change { way, was, .. } in values {
        if let (Way::ModelBehind(key), Some(fields)) = (way, was.as_object()) {
            for (field, value) in fields {
                change["models"][key][field] = value.clone();
            }
        }
    }
    let change = match change {
        Value::Object(change) => change,
        _ => Map::new(),
    };
    (change, agents_addresses)
}
