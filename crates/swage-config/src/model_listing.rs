//! What each provider's model listing offers, kept apart from what the
//! owner decided about a model, and the catalogue the two make together.
//!
//! The owner's rows are the `[models.entries.<key>]` tables of
//! `config.toml`: each names a provider and a model and carries what the
//! owner set on it — aliases, overrides of what the listing declares, and
//! whether it is offered at all. What a provider's endpoint offers is
//! [`ModelListings`], kept in [`MODEL_LISTINGS_FILE`] beside the
//! configuration and written only by the gateway as it reads each listing.
//!
//! The catalogue a turn and every model menu draw on is the two combined
//! ([`ModelCatalogConfig::serve`]):
//!
//! - every owner row takes what its provider's listing declares about its
//!   model, and is offered unless the owner switched it off;
//! - every model a listing names that no owner row names is offered too,
//!   under the key [`listing_key`] gives it, with nothing set of its own;
//! - a listing describes the endpoint it was read from, and serves nothing
//!   once its provider reaches another.
//!
//! A model a listing drops leaves the catalogue unless an owner row names
//! it, and comes back when the listing names it again; what the owner
//! wrote stays in `config.toml` throughout. An owner row whose model the
//! last listing read from its provider does not name is marked missing
//! from it, whether or not an earlier listing named the model.
//!
//! The same file holds what Swage found by asking a model itself
//! ([`ProviderChecks`]), so everything Swage found about a model on a
//! provider, with where each answer came from, is in one place: a listing
//! states an answer, a check finds one the listing does not state, and
//! `serve` hands a row both. A check is kept for the endpoint it was made
//! on, whether or not a listing names its model, and what it found is
//! written only through [`ModelListings::record_check`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{ConfigProblem, ConfigProblemKind};
use crate::model::{
    Checked, CheckedCapabilities, ListedCapabilities, ModelCatalogConfig, ModelEndpointConfig,
    OpenAiApi, Protocol, ProviderCatalogConfig, ProviderEndpointConfig, Sourced,
};

/// The file, beside the global `config.toml`, that holds every provider's
/// last-read model listing and what checks of its models found.
pub const MODEL_LISTINGS_FILE: &str = "model-listings.json";

/// The catalogue key a model offered by its provider's listing alone takes.
pub fn listing_key(provider_id: &str, model_id: &str) -> String {
    format!("{provider_id}/{model_id}")
}

/// What every provider's endpoint offered when its listing was last read,
/// keyed by provider id, what checks of its models found, and the default
/// model Swage chose from what was offered.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelListings {
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderListing>,
    /// What checks of each provider's models found, keyed by provider id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub checks: BTreeMap<String, ProviderChecks>,
    /// The catalogue key of the default model Swage chose from what was
    /// offered, while the owner has chosen none. It is kept here and not in
    /// `config.toml`, which holds only the owner's choice, and is chosen
    /// again when what is offered no longer includes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_default: Option<String>,
}

/// One provider's listing, and the endpoint it was read from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderListing {
    pub endpoint: ListingEndpoint,
    /// Every model the listing has named since it was first read from this
    /// endpoint, keyed by the provider's model id.
    #[serde(default)]
    pub models: BTreeMap<String, ListedModel>,
}

/// What a listing declares about one model.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ListedModel {
    #[serde(default, skip_serializing_if = "ListedCapabilities::is_empty")]
    pub listed: ListedCapabilities,
    /// Whether the listing, when last read, no longer named the model. What
    /// it last declared is kept for an owner row that still names it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub missing: bool,
}

/// What checks of one provider's models found, and the endpoint they were
/// made on. A check describes the model as that endpoint serves it, and
/// serves nothing once its provider reaches another.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderChecks {
    /// Which account answered, even when its key is replaced in place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<crate::KeyMark>,
    pub endpoint: ListingEndpoint,
    /// Every model checked on this endpoint, keyed by the provider's model
    /// id, whether or not the provider's listing names it.
    #[serde(default)]
    pub models: BTreeMap<String, CheckedModel>,
}

/// API discovery belongs to the endpoint. Every other answer belongs to
/// the API the model was asked over, even when the same relay answers both.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CheckedModel {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<Checked<OpenAiApi>>,
    #[serde(default)]
    pub findings: BTreeMap<CheckApi, ApiFindings>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckApi {
    ChatCompletions,
    Responses,
    /// The protocol itself specifies the only API.
    Native,
}

impl From<Option<OpenAiApi>> for CheckApi {
    fn from(api: Option<OpenAiApi>) -> Self {
        match api {
            Some(OpenAiApi::ChatCompletions) => Self::ChatCompletions,
            Some(OpenAiApi::Responses) => Self::Responses,
            None => Self::Native,
        }
    }
}

/// A relay can hand one model to several upstream providers. Each keeps
/// its own findings, separate from those the endpoint answered directly.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ApiFindings {
    /// What was found where the endpoint named no upstream provider.
    #[serde(default, skip_serializing_if = "CheckedCapabilities::is_empty")]
    pub found: CheckedCapabilities,
    /// What was found where the endpoint relayed the model to an upstream
    /// provider it named, keyed by that name as the endpoint gave it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub upstreams: BTreeMap<String, CheckedCapabilities>,
}

impl ApiFindings {
    /// A relay may stop naming its upstream and start again. Compare the
    /// named providers' agreement with the unnamed result question by
    /// question, since a check may have asked only some of them.
    fn current(&self) -> CheckedCapabilities {
        if self.upstreams.is_empty() {
            return self.found.clone();
        }
        let named = CheckedCapabilities::agreed(&self.upstreams);
        let unnamed = &self.found;
        let latest = |question: fn(&CheckedCapabilities) -> Option<Checked<bool>>| {
            let agreed = question(&named);
            let anonymous = question(unnamed);
            if agreed.map(|n| n.checked_at) >= anonymous.map(|u| u.checked_at) {
                // A failure at one upstream can mask disagreement, or a
                // missing answer, at another. Only an isolated failure can
                // fall back to an earlier answer from the relay itself.
                if self.upstreams.len() > 1 && agreed.is_some_and(|a| a.failed) {
                    return agreed;
                }
                Checked::newest(anonymous, agreed)
            } else {
                Checked::newest(agreed, anonymous)
            }
        };

        let mut current = CheckedCapabilities {
            asked_over: named.asked_over,
            accepts_supplied_reasoning: latest(|answers| answers.accepts_supplied_reasoning),
            drops_earlier_reasoning: latest(|answers| answers.drops_earlier_reasoning),
            reads_images: latest(|answers| answers.reads_images),
            supports_tools: latest(|answers| answers.supports_tools),
            several_tool_calls: latest(|answers| answers.several_tool_calls),
            api: None,
            through: Vec::new(),
        };
        // Only name upstreams if they contributed to the current findings.
        if current != *unnamed {
            current.through = named.through;
        }
        current
    }
}

/// What makes two provider entries reach the same listing: the same
/// protocol, address, adapter and credential, or the same installed program
/// working on the same account.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListingEndpoint {
    pub protocol: Protocol,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_secret_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// The installed program that gave the listing, where one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<ListingProgram>,
}

/// What an installed program is started as, which decides the account whose
/// models it lists.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListingProgram {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_dir: Option<PathBuf>,
    #[serde(default)]
    pub program_setup: bool,
}

impl PartialEq for ListingEndpoint {
    /// Releases 0.3.0 and 0.4.0 kept a program's listing without saying how the program
    /// was started, and let none work on its own setup. Such a listing is
    /// the provider's until it is next read, unless the provider's program
    /// now works on that: a program is asked for its models only when a
    /// person asks for them.
    fn eq(&self, other: &Self) -> bool {
        let reached = |endpoint: &Self| {
            (
                endpoint.protocol.clone(),
                endpoint.base_url.clone(),
                endpoint.adapter.clone(),
                endpoint.api_key_secret_ref.clone(),
                endpoint.api_key_env.clone(),
            )
        };
        let same_program = match (&self.program, &other.program) {
            (Some(one), Some(other)) => one == other,
            (Some(program), None) | (None, Some(program)) => !program.program_setup,
            (None, None) => true,
        };
        reached(self) == reached(other) && same_program
    }
}

impl ListingEndpoint {
    pub fn of(provider: &ProviderEndpointConfig) -> Self {
        Self {
            protocol: provider.protocol.clone(),
            base_url: provider.base_url.clone(),
            adapter: provider.adapter.clone(),
            api_key_secret_ref: provider.api_key_secret_ref.clone(),
            api_key_env: provider.api_key_env.clone(),
            program: provider
                .protocol
                .runs_installed_program()
                .then(|| ListingProgram {
                    command: provider.command.clone(),
                    state_dir: provider.state_dir.clone(),
                    program_setup: provider.program_setup,
                }),
        }
    }
}

/// What following a listing changed about one model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListingChange {
    /// The listing names a model it did not name before.
    Added(String),
    /// The listing declares something else about a model it names.
    Declared(String),
    /// The listing no longer names a model it named.
    Missing(String),
    /// The listing was read from its provider's endpoint for the first
    /// time, which marks every model it does not name as missing.
    FirstRead,
}

impl ModelListings {
    pub fn path(root: &Path) -> PathBuf {
        root.join(MODEL_LISTINGS_FILE)
    }

    /// Read the listings kept under `root`; an absent file holds none. A
    /// configuration load takes a file this cannot read as holding none, and
    /// the gateway warns of it as it starts.
    pub fn load(root: &Path) -> Result<Self, ConfigProblem> {
        let path = Self::path(root);
        let problem = |message: String| ConfigProblem {
            file_path: path.clone(),
            field_path: None,
            kind: ConfigProblemKind::DiscoveryError { message },
        };
        match std::fs::read_to_string(&path) {
            Ok(body) => serde_json::from_str(&body).map_err(|error| {
                problem(format!("the saved model listings cannot be read ({error})"))
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(problem(format!(
                "failed to read the saved model listings: {error}"
            ))),
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("model listings serialise as JSON")
    }

    /// The listing `provider_id` serves while it reaches `provider`.
    pub fn for_provider(
        &self,
        provider_id: &str,
        provider: &ProviderEndpointConfig,
    ) -> Option<&ProviderListing> {
        self.providers
            .get(provider_id)
            .filter(|listing| listing.endpoint == ListingEndpoint::of(provider))
    }

    /// Take what `provider_id`'s listing, read just now from `provider`,
    /// declares. A model it no longer names is kept, marked missing; a
    /// listing earlier read from another endpoint is replaced whole. Returns
    /// what changed, in model id order.
    pub fn follow(
        &mut self,
        provider_id: &str,
        provider: &ProviderEndpointConfig,
        listing: impl IntoIterator<Item = (String, ListedCapabilities)>,
    ) -> Vec<ListingChange> {
        let endpoint = ListingEndpoint::of(provider);
        let mut changes = Vec::new();
        let entry = self
            .providers
            .entry(provider_id.to_owned())
            .or_insert_with(|| {
                changes.push(ListingChange::FirstRead);
                ProviderListing {
                    endpoint: endpoint.clone(),
                    models: BTreeMap::new(),
                }
            });
        if entry.endpoint != endpoint {
            changes.push(ListingChange::FirstRead);
            *entry = ProviderListing {
                endpoint,
                models: BTreeMap::new(),
            };
        } else {
            entry.endpoint = endpoint;
        }
        let listing: BTreeMap<String, ListedCapabilities> = listing.into_iter().collect();
        for (model_id, model) in &mut entry.models {
            if !listing.contains_key(model_id) && !model.missing {
                model.missing = true;
                changes.push(ListingChange::Missing(model_id.clone()));
            }
        }
        for (model_id, listed) in listing {
            match entry.models.get_mut(&model_id) {
                Some(model) if model.listed == listed && !model.missing => {}
                Some(model) => {
                    model.listed = listed;
                    model.missing = false;
                    changes.push(ListingChange::Declared(model_id));
                }
                None => {
                    entry.models.insert(
                        model_id.clone(),
                        ListedModel {
                            listed,
                            missing: false,
                        },
                    );
                    changes.push(ListingChange::Added(model_id));
                }
            }
        }
        changes
    }

    /// Keep only the listings still read from, and the checks still made
    /// on, the endpoint their provider reaches; a provider removed, or
    /// pointed elsewhere, has its listing read and its models checked
    /// afresh.
    pub fn retain_current(&mut self, providers: &HashMap<String, ProviderEndpointConfig>) {
        let reaches = |provider_id: &String, endpoint: &ListingEndpoint| {
            providers
                .get(provider_id)
                .is_some_and(|provider| *endpoint == ListingEndpoint::of(provider))
        };
        self.providers
            .retain(|provider_id, listing| reaches(provider_id, &listing.endpoint));
        self.checks
            .retain(|provider_id, checks| reaches(provider_id, &checks.endpoint));
    }

    /// What is known of `model_id` from checks while `provider_id` reaches
    /// `provider`, and which of OpenAI's APIs it is spoken to in for that:
    /// the latest finding for each question, requiring agreement among
    /// named upstreams since the relay chooses which serves the next
    /// request. Answers from another API are left out.
    pub fn found_of(
        &self,
        provider_id: &str,
        provider: &ProviderEndpointConfig,
        model_id: &str,
    ) -> (CheckedCapabilities, Option<Sourced<OpenAiApi>>) {
        let model = self
            .checks
            .get(provider_id)
            .filter(|checks| checks.endpoint == ListingEndpoint::of(provider))
            .and_then(|checks| checks.models.get(model_id));
        let answered = model.and_then(|model| model.api);
        let api = provider.settled_api(answered);
        let spoken = match provider.protocol {
            Protocol::OpenAi => Some(api.map_or(OpenAiApi::ChatCompletions, |api| api.value)),
            Protocol::OpenAiResponses => Some(OpenAiApi::Responses),
            _ => None,
        };
        let mut found = model
            .and_then(|model| model.findings.get(&spoken.into()))
            .map(ApiFindings::current)
            .unwrap_or_default();
        found.api = answered;
        (found, api)
    }

    /// Keep what a check of `model_id`, made just now on `provider`, found:
    /// each answer the check asked for replaces the one held, found or not,
    /// and an answer it did not ask for stays ([`CheckedCapabilities::take_from`]).
    /// `upstream` is the upstream provider the endpoint named for the
    /// requests, if it named one. Checks earlier made on another endpoint
    /// are dropped. Returns whether anything held changed.
    pub fn record_check(
        &mut self,
        provider_id: &str,
        provider: &ProviderEndpointConfig,
        model_id: &str,
        upstream: Option<&str>,
        mut found: CheckedCapabilities,
        key: Option<crate::KeyMark>,
    ) -> bool {
        let endpoint = ListingEndpoint::of(provider);
        let before = self.checks.get(provider_id).cloned();
        if before
            .as_ref()
            .is_some_and(|held| held.endpoint != endpoint || held.key != key)
        {
            self.checks.remove(provider_id);
        }
        let checks = self
            .checks
            .entry(provider_id.to_owned())
            .or_insert_with(|| ProviderChecks {
                endpoint,
                key,
                models: BTreeMap::new(),
            });
        let model = checks.models.entry(model_id.to_owned()).or_default();
        model.api = Checked::newest(model.api, found.api.take());
        if !found.is_empty() {
            let on_api = model.findings.entry(found.asked_over.into()).or_default();
            match upstream {
                Some(upstream) => on_api.upstreams.entry(upstream.to_owned()).or_default(),
                None => &mut on_api.found,
            }
            .take_from(found);
        }
        before.as_ref() != self.checks.get(provider_id)
    }
}

impl ModelEndpointConfig {
    /// Whether the owner has set nothing on this row: it is offered, and
    /// carries no alias, override or preset of its own.
    pub fn sets_nothing_of_its_own(&self) -> bool {
        self.offered
            && self.aliases.is_empty()
            && self.context_window.is_none()
            && self.generation_preset.is_none()
            && self.default_effort.is_none()
            && self.capabilities.is_empty()
    }
}

impl ModelCatalogConfig {
    /// Every row the catalogue holds, offered or not.
    pub fn every_row(&self) -> impl Iterator<Item = (&String, &ModelEndpointConfig)> {
        self.entries.iter().chain(self.withheld.iter())
    }

    /// The keys whose per-model settings are kept: every row, offered or
    /// switched off, and every model a saved listing has named, including
    /// one it no longer names, which comes back under the same key when the
    /// listing names it again. A key leaves only when the owner removes its
    /// row or the listing that named it is gone.
    pub fn keys_with_settings(&self) -> HashSet<String> {
        let listed = self
            .listings
            .providers
            .iter()
            .flat_map(|(provider_id, listing)| {
                listing
                    .models
                    .keys()
                    .map(move |model_id| listing_key(provider_id, model_id))
            });
        self.every_row()
            .map(|(key, _)| key.clone())
            .chain(listed)
            .collect()
    }

    /// Combine the owner's rows with what each provider's listing offers.
    ///
    /// The owner's rows are every row the catalogue holds, offered or
    /// withheld, except those a listing alone supplied; `serve` may be run
    /// again over its own result. Afterwards `entries` holds what is
    /// offered and `withheld` the owner's rows switched off. The model the
    /// default names is offered whatever its listing says of it, marked
    /// missing where no listing names it.
    pub fn serve(&mut self, providers: &ProviderCatalogConfig) {
        let rows: Vec<(String, ModelEndpointConfig)> = std::mem::take(&mut self.entries)
            .into_iter()
            .chain(std::mem::take(&mut self.withheld))
            .filter(|(_, row)| !row.from_listing)
            .collect();
        let listing_of = |provider_id: &str| {
            providers
                .entries
                .get(provider_id)
                .and_then(|provider| self.listings.for_provider(provider_id, provider))
        };
        let checked_of = |provider_id: &str, model_id: &str| {
            providers
                .entries
                .get(provider_id)
                .map(|provider| self.listings.found_of(provider_id, provider, model_id))
                .unwrap_or_default()
        };
        let named: HashSet<(String, String)> = rows
            .iter()
            .map(|(_, row)| (row.provider_id.clone(), row.model_id.clone()))
            .collect();
        let mut entries = HashMap::new();
        let mut withheld = HashMap::new();
        for (key, mut row) in rows {
            // A listing read from the row's provider that does not name its
            // model marks it missing, whether or not it ever named it.
            let listing = listing_of(&row.provider_id);
            let listed = listing.and_then(|listing| listing.models.get(&row.model_id));
            row.listed = listed.map(|model| model.listed.clone()).unwrap_or_default();
            (row.checked, row.served_api) = checked_of(&row.provider_id, &row.model_id);
            row.missing_from_listing = listing.is_some()
                && listed.is_none_or(|model| {
                    model.missing
                        || (key == self.default && model.listed.answers_chat == Some(false))
                });
            if row.offered {
                entries.insert(key, row);
            } else {
                withheld.insert(key, row);
            }
        }
        // By provider id, so where two providers' listings yield one key
        // (`local`'s `sub/alpha` and `local/sub`'s `alpha`) the same one is
        // served on every load.
        let mut listed_providers: Vec<_> = providers.entries.iter().collect();
        listed_providers.sort_by_key(|(provider_id, _)| *provider_id);
        for (provider_id, provider) in listed_providers {
            let Some(listing) = self.listings.for_provider(provider_id, provider) else {
                continue;
            };
            for (model_id, model) in &listing.models {
                let key = listing_key(provider_id, model_id);
                // A model its listing says answers no chat, an embedding or
                // speech-recognition model for instance, is never offered on
                // the listing's word alone: a turn on it can only fail. The
                // default is the exception, kept served whatever its listing
                // last said of it, as an owner's row for it would be.
                if (key != self.default
                    && (model.missing || model.listed.answers_chat == Some(false)))
                    || named.contains(&(provider_id.clone(), model_id.clone()))
                    || entries.contains_key(&key)
                    || withheld.contains_key(&key)
                {
                    continue;
                }
                let (checked, served_api) = checked_of(provider_id, model_id);
                entries.insert(
                    key,
                    ModelEndpointConfig {
                        provider_id: provider_id.clone(),
                        model_id: model_id.clone(),
                        listed: model.listed.clone(),
                        checked,
                        served_api,
                        missing_from_listing: model.missing
                            || model.listed.answers_chat == Some(false),
                        from_listing: true,
                        ..ModelEndpointConfig::default()
                    },
                );
            }
        }
        // A default no listing names, its listings lost or never read, is
        // still served under its listing key, marked missing, until a
        // listing names it again: a listing that cannot be read leaves the
        // owner's choice standing. A key more than one provider could have
        // written is not guessed at; validation names the providers.
        if !self.default.is_empty()
            && !entries.contains_key(&self.default)
            && !withheld.contains_key(&self.default)
            && let [(provider_id, model_id)] =
                listing_key_readings(&self.default, providers).as_slice()
        {
            let (checked, served_api) = checked_of(provider_id, model_id);
            entries.insert(
                self.default.clone(),
                ModelEndpointConfig {
                    provider_id: (*provider_id).to_owned(),
                    model_id: (*model_id).to_owned(),
                    checked,
                    served_api,
                    missing_from_listing: true,
                    from_listing: true,
                    ..ModelEndpointConfig::default()
                },
            );
        }
        self.entries = entries;
        self.withheld = withheld;
    }

    /// Settle the default Swage chooses where the owner has chosen none,
    /// from what `serve` left offered, and record it in the listings.
    ///
    /// Swage's earlier choice stands while it is offered. Otherwise the
    /// default is the model offered under another key that is the same
    /// upstream model as `earlier` (the default in force before, whose row
    /// may have been removed), else the first model offered by key. With
    /// nothing offered the default is left empty. Returns the default
    /// settled, if any.
    pub fn settle_automatic_default(
        &mut self,
        earlier: Option<&ModelEndpointConfig>,
    ) -> Option<&str> {
        let kept = self
            .listings
            .settled_default
            .take()
            .filter(|settled| self.entries.contains_key(settled));
        let chosen = kept.or_else(|| {
            let mut keys: Vec<&String> = self.entries.keys().collect();
            keys.sort();
            keys.iter()
                .find(|key| {
                    let model = &self.entries[key.as_str()];
                    earlier.is_some_and(|earlier| {
                        earlier.provider_id == model.provider_id
                            && earlier.model_id == model.model_id
                    })
                })
                .or(keys.first())
                .map(|key| (*key).clone())
        });
        self.default = chosen.clone().unwrap_or_default();
        self.listings.settled_default = chosen;
        self.listings.settled_default.as_deref()
    }

    /// Whether the default in force is the one Swage chose, rather than
    /// the owner's.
    pub fn default_is_automatic(&self) -> bool {
        !self.default.is_empty()
            && self.listings.settled_default.as_deref() == Some(self.default.as_str())
    }
}

/// Each provider `providers` holds, with its model id, that could have
/// written `key` as a listing key. A provider id may itself hold `/`, so
/// `local/sub/alpha` is `local`'s `sub/alpha` or `local/sub`'s `alpha`
/// where both providers exist.
pub fn listing_key_readings<'a>(
    key: &'a str,
    providers: &ProviderCatalogConfig,
) -> Vec<(&'a str, &'a str)> {
    key.match_indices('/')
        .map(|(at, _)| (&key[..at], &key[at + 1..]))
        .filter(|(provider_id, model_id)| {
            !model_id.is_empty() && providers.entries.contains_key(*provider_id)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(base_url: &str) -> ProviderEndpointConfig {
        ProviderEndpointConfig {
            protocol: Protocol::OpenAi,
            base_url: Some(base_url.to_owned()),
            ..ProviderEndpointConfig::default()
        }
    }

    fn providers(base_url: &str) -> ProviderCatalogConfig {
        ProviderCatalogConfig {
            default: "local".into(),
            entries: HashMap::from([("local".to_owned(), provider(base_url))]),
        }
    }

    fn named(name: &str) -> ListedCapabilities {
        ListedCapabilities {
            name: Some(name.to_owned()),
            ..ListedCapabilities::default()
        }
    }

    fn row(model_id: &str) -> ModelEndpointConfig {
        ModelEndpointConfig {
            provider_id: "local".into(),
            model_id: model_id.into(),
            ..ModelEndpointConfig::default()
        }
    }

    fn catalogue(
        rows: &[(&str, ModelEndpointConfig)],
        listings: ModelListings,
    ) -> ModelCatalogConfig {
        ModelCatalogConfig {
            light: String::new(),
            default: String::new(),
            entries: rows
                .iter()
                .map(|(key, row)| ((*key).to_owned(), row.clone()))
                .collect(),
            withheld: HashMap::new(),
            listings,
        }
    }

    /// Another account may be offered other models, so what the last one was
    /// offered goes with it.
    #[test]
    fn a_program_s_listing_is_of_the_account_it_works_on() {
        let on_plan = ProviderEndpointConfig {
            protocol: Protocol::ClaudeSubscription,
            ..ProviderEndpointConfig::default()
        };
        let asked = ListingEndpoint::of(&on_plan);
        for (changed, same) in [
            (on_plan.clone(), true),
            (
                ProviderEndpointConfig {
                    program_setup: true,
                    ..on_plan.clone()
                },
                false,
            ),
            (
                ProviderEndpointConfig {
                    command: Some("another-claude".to_owned()),
                    ..on_plan.clone()
                },
                false,
            ),
        ] {
            assert_eq!(asked == ListingEndpoint::of(&changed), same, "{changed:?}");
        }

        // A release that let no program work on its own setup kept nothing of
        // how it was started.
        let mut kept = serde_json::to_value(&asked).unwrap();
        kept.as_object_mut().unwrap().remove("program");
        let kept: ListingEndpoint = serde_json::from_value(kept).unwrap();
        assert_eq!(kept, asked);
        let on_own_setup = ProviderEndpointConfig {
            program_setup: true,
            ..on_plan
        };
        assert_ne!(kept, ListingEndpoint::of(&on_own_setup));
    }

    fn listed(models: &[&str]) -> ModelListings {
        let mut listings = ModelListings::default();
        listings.follow(
            "local",
            &provider("http://a/v1"),
            models
                .iter()
                .map(|id| ((*id).to_owned(), named(&id.to_uppercase()))),
        );
        listings
    }

    fn dropped(answer: Option<bool>) -> CheckedCapabilities {
        CheckedCapabilities {
            drops_earlier_reasoning: Some(crate::Checked {
                answer,
                failed: false,
                checked_at: chrono::DateTime::UNIX_EPOCH,
            }),
            asked_over: Some(OpenAiApi::ChatCompletions),
            ..CheckedCapabilities::default()
        }
    }

    /// A check is kept for the endpoint it was made on, for a model no
    /// listing names as for one it does, and reaches the model's row with
    /// the listing.
    #[test]
    fn a_check_s_findings_reach_the_row_while_its_provider_reaches_the_endpoint_checked() {
        let mut listings = listed(&["alpha"]);
        let endpoint = provider("http://a/v1");
        assert!(listings.record_check(
            "local",
            &endpoint,
            "alpha",
            None,
            dropped(Some(false)),
            None
        ));
        assert!(listings.record_check("local", &endpoint, "unlisted", None, dropped(None), None));
        assert!(
            !listings.record_check(
                "local",
                &endpoint,
                "alpha",
                None,
                dropped(Some(false)),
                None
            ),
            "the same finding again changes nothing"
        );

        let mut served = catalogue(&[("mine", row("unlisted"))], listings.clone());
        served.serve(&providers("http://a/v1"));
        assert_eq!(served.entries["local/alpha"].checked, dropped(Some(false)));
        assert_eq!(served.entries["mine"].checked, dropped(None));
        assert_eq!(
            served.entries["local/alpha"].listed,
            named("ALPHA"),
            "a check leaves what the listing declares as it was"
        );

        let mut elsewhere = catalogue(&[("mine", row("unlisted"))], listings.clone());
        elsewhere.serve(&providers("http://b/v1"));
        assert!(
            elsewhere.entries["mine"].checked.is_empty(),
            "a check of one endpoint says nothing of another"
        );

        listings.retain_current(&providers("http://b/v1").entries);
        assert!(listings.checks.is_empty());
    }

    #[test]
    fn replacing_a_key_discards_checks_of_all_models_under_the_old_account() {
        let mut listings = listed(&["alpha", "beta"]);
        let endpoint = provider("http://a/v1");
        for (model, key) in [("alpha", 1), ("beta", 1), ("beta", 2)] {
            listings.record_check(
                "local",
                &endpoint,
                model,
                None,
                dropped(Some(true)),
                Some(crate::KeyMark::from_keyed_digest(&[key; 48])),
            );
            listings = serde_json::from_str(&listings.to_json()).unwrap();
            assert_eq!(
                listings.found_of("local", &endpoint, "alpha").0.is_empty(),
                key == 2
            );
            assert!(listings.for_provider("local", &endpoint).is_some());
        }
    }

    /// What is found through one upstream provider is kept apart from what
    /// is found through another, and from the endpoint's own answer.
    #[test]
    fn a_relay_s_upstreams_each_keep_what_was_found_through_them() {
        let mut listings = ModelListings::default();
        let endpoint = provider("http://a/v1");
        listings.record_check(
            "local",
            &endpoint,
            "alpha",
            Some("one"),
            dropped(Some(true)),
            None,
        );
        listings.record_check(
            "local",
            &endpoint,
            "alpha",
            Some("two"),
            dropped(Some(false)),
            None,
        );

        let kept = &listings.checks["local"].models["alpha"].findings[&CheckApi::ChatCompletions];
        assert_eq!(kept.upstreams["one"], dropped(Some(true)));
        assert_eq!(kept.upstreams["two"], dropped(Some(false)));
        assert!(
            kept.found.is_empty(),
            "nothing was found with no upstream named"
        );

        // Which of them answers next is the relay's choice, so the row
        // reads only what they agree on.
        let read = |listings: &ModelListings| listings.found_of("local", &endpoint, "alpha").0;
        let answer = read(&listings).drops_earlier_reasoning.unwrap().answer;
        assert_eq!(answer, None);
        assert_eq!(read(&listings).through, ["one", "two"]);
        listings.record_check(
            "local",
            &endpoint,
            "alpha",
            Some("two"),
            dropped(Some(true)),
            None,
        );
        let answer = read(&listings).drops_earlier_reasoning.unwrap().answer;
        assert_eq!(answer, Some(true));

        let saved: ModelListings = serde_json::from_str(&listings.to_json()).unwrap();
        assert_eq!(saved, listings, "the findings are saved as they are held");
    }

    /// An answer one upstream gave does not stand for another that was not
    /// asked, and an upstream asked over the other API is not counted.
    #[test]
    fn an_upstream_not_asked_leaves_an_answer_not_known() {
        let mut listings = ModelListings::default();
        let endpoint = provider("http://a/v1");
        let tools = crate::Checked {
            answer: Some(false),
            failed: false,
            checked_at: chrono::DateTime::UNIX_EPOCH,
        };
        let with_tools = CheckedCapabilities {
            supports_tools: Some(tools),
            ..dropped(Some(true))
        };
        let record = |listings: &mut ModelListings, upstream, found| {
            listings.record_check("local", &endpoint, "alpha", Some(upstream), found, None);
        };
        record(&mut listings, "one", dropped(Some(true)));
        record(&mut listings, "two", with_tools.clone());
        let (found, _) = listings.found_of("local", &endpoint, "alpha");
        assert_eq!(found.supports_tools.unwrap().answer, None);
        assert_eq!(found.drops_earlier_reasoning.unwrap().answer, Some(true));

        let over_responses = CheckedCapabilities {
            asked_over: Some(OpenAiApi::Responses),
            ..dropped(Some(false))
        };
        record(&mut listings, "one", over_responses);
        let (found, _) = listings.found_of("local", &endpoint, "alpha");
        // Both upstreams still serve Chat. Only one was asked about tools there.
        assert_eq!(found.supports_tools.unwrap().answer, None);
        assert_eq!(found.through, ["one", "two"]);
        let mut responses = endpoint.clone();
        responses.api = Some(OpenAiApi::Responses);
        let (found, _) = listings.found_of("local", &responses, "alpha");
        assert_eq!(found.through, ["one"]);
        assert_eq!(found.drops_earlier_reasoning.unwrap().answer, Some(false));
    }

    fn relay_routes() -> [ProviderEndpointConfig; 3] {
        [
            ProviderEndpointConfig {
                api: Some(OpenAiApi::ChatCompletions),
                ..provider("http://a/v1")
            },
            ProviderEndpointConfig {
                api: Some(OpenAiApi::Responses),
                ..provider("http://a/v1")
            },
            ProviderEndpointConfig {
                protocol: Protocol::OpenRouter,
                ..provider("http://a/v1")
            },
        ]
    }

    fn answer(second: i64, value: bool) -> Option<Checked<bool>> {
        Some(Checked {
            checked_at: chrono::DateTime::from_timestamp(second, 0).unwrap(),
            answer: Some(value),
            failed: false,
        })
    }

    #[test]
    fn named_tools_leave_an_unnamed_image_answer_settled_on_every_use() {
        for endpoint in relay_routes() {
            let mut listings = ModelListings::default();
            let tools = CheckedCapabilities {
                asked_over: endpoint.api,
                supports_tools: answer(1, true),
                ..Default::default()
            };
            listings.record_check("local", &endpoint, "alpha", Some("one"), tools, None);
            let images = CheckedCapabilities {
                asked_over: endpoint.api,
                reads_images: answer(2, true),
                ..Default::default()
            };
            listings.record_check("local", &endpoint, "alpha", None, images, None);
            let mut models = catalogue(
                &[("mine", row("alpha"))],
                serde_json::from_str(&listings.to_json()).unwrap(),
            );
            let providers = ProviderCatalogConfig {
                default: "local".into(),
                entries: HashMap::from([("local".into(), endpoint)]),
            };
            // A present, successful check closes the question at each use.
            for _ in 0..2 {
                models.serve(&providers);
                let checked = &models.entries["mine"].checked;
                assert_eq!(checked.reads_images, answer(2, true));
                assert_eq!(checked.supports_tools, answer(1, true));
                assert_eq!(checked.through, ["one"]);
            }
        }
    }

    #[test]
    fn a_later_unnamed_image_answer_wins_in_either_direction() {
        for endpoint in relay_routes() {
            for earlier in [false, true] {
                let mut listings = ModelListings::default();
                for (name, reads_images) in [
                    (Some("one"), answer(1, earlier)),
                    (None, answer(2, !earlier)),
                ] {
                    let finding = CheckedCapabilities {
                        asked_over: endpoint.api,
                        reads_images,
                        ..Default::default()
                    };
                    listings.record_check("local", &endpoint, "alpha", name, finding, None);
                }
                let (found, _) = listings.found_of("local", &endpoint, "alpha");
                assert_eq!(found.reads_images, answer(2, !earlier));
                assert!(found.through.is_empty());
            }
        }
    }

    #[test]
    fn when_names_return_the_named_answers_must_still_agree() {
        for endpoint in relay_routes() {
            let mut listings = ModelListings::default();
            for (second, name, value, expected) in [
                (1, Some("one"), false, Some(false)),
                (2, None, true, Some(true)),
                (3, Some("one"), false, Some(false)),
                (4, Some("two"), true, None),
                (5, Some("one"), true, Some(true)),
            ] {
                let finding = CheckedCapabilities {
                    asked_over: endpoint.api,
                    reads_images: answer(second, value),
                    ..Default::default()
                };
                listings.record_check("local", &endpoint, "alpha", name, finding, None);
                let (found, _) = listings.found_of("local", &endpoint, "alpha");
                assert_eq!(
                    found.reads_images.unwrap().answer,
                    expected,
                    "check {second}"
                );
            }
        }
    }

    #[test]
    fn failed_upstream_cannot_restore_an_older_anonymous_answer() {
        for endpoint in relay_routes() {
            let mut listings = ModelListings::default();
            for (name, images) in [
                (None, answer(1, true)),
                (Some("one"), answer(2, false)),
                (
                    Some("two"),
                    Some(Checked {
                        checked_at: chrono::DateTime::from_timestamp(3, 0).unwrap(),
                        failed: true,
                        answer: None,
                    }),
                ),
            ] {
                let finding = CheckedCapabilities {
                    asked_over: endpoint.api,
                    reads_images: images,
                    ..Default::default()
                };
                listings.record_check("local", &endpoint, "alpha", name, finding, None);
            }
            let (found, _) = listings.found_of("local", &endpoint, "alpha");
            let images = found.reads_images.unwrap();
            assert_eq!(images.answer, None);
            assert!(images.failed);
            assert_eq!(found.through, ["one", "two"]);
        }
    }

    #[test]
    fn a_failed_request_keeps_the_answer_even_if_the_relay_changes_what_it_names() {
        for endpoint in relay_routes() {
            for (first, next) in [(None, Some("one")), (Some("one"), None)] {
                let mut listings = ModelListings::default();
                let earlier = CheckedCapabilities {
                    asked_over: endpoint.api,
                    accepts_supplied_reasoning: answer(1, true),
                    drops_earlier_reasoning: answer(1, false),
                    several_tool_calls: answer(1, false),
                    ..Default::default()
                };
                listings.record_check("local", &endpoint, "alpha", first, earlier, None);
                let later = CheckedCapabilities {
                    asked_over: endpoint.api,
                    accepts_supplied_reasoning: Some(Checked {
                        checked_at: chrono::DateTime::from_timestamp(2, 0).unwrap(),
                        failed: true,
                        answer: None,
                    }),
                    drops_earlier_reasoning: answer(2, true),
                    several_tool_calls: answer(2, true),
                    ..Default::default()
                };
                listings.record_check("local", &endpoint, "alpha", next, later, None);
                let (found, _) = listings.found_of("local", &endpoint, "alpha");
                assert_eq!(found.accepts_supplied_reasoning, answer(1, true));
                assert_eq!(found.drops_earlier_reasoning, answer(2, true));
                assert_eq!(found.several_tool_calls, answer(2, true));
            }
        }
    }

    #[test]
    fn both_apis_keep_their_own_answers_across_reload_and_rechecks() {
        for upstream in [None, Some("same relay")] {
            let mut listings = ModelListings::default();
            let mut endpoint = provider("http://a/v1");
            for (round, (api, answer)) in [
                (OpenAiApi::ChatCompletions, true),
                (OpenAiApi::Responses, false),
                (OpenAiApi::ChatCompletions, true),
            ]
            .into_iter()
            .enumerate()
            {
                endpoint.api = Some(api);
                let finding = CheckedCapabilities {
                    asked_over: Some(api),
                    reads_images: Some(Checked {
                        answer: Some(answer),
                        failed: false,
                        checked_at: chrono::DateTime::UNIX_EPOCH,
                    }),
                    ..Default::default()
                };
                listings.record_check("local", &endpoint, "alpha", upstream, finding, None);
                listings = serde_json::from_str(&listings.to_json()).unwrap();
                for (known, expected) in [
                    (OpenAiApi::ChatCompletions, true),
                    (OpenAiApi::Responses, false),
                ] {
                    let mut selected = endpoint.clone();
                    selected.api = Some(known);
                    if round == 0 && known != api {
                        continue;
                    }
                    let (found, _) = listings.found_of("local", &selected, "alpha");
                    assert_eq!(found.reads_images.unwrap().answer, Some(expected));
                }
            }
        }
    }

    /// What was asked over one of OpenAI's APIs says nothing of the model
    /// over the other, which a person can set the provider to.
    #[test]
    fn findings_reach_the_row_only_over_the_api_they_were_asked_over() {
        let mut listings = ModelListings::default();
        let mut endpoint = provider("http://a/v1");
        listings.record_check(
            "local",
            &endpoint,
            "alpha",
            None,
            dropped(Some(false)),
            None,
        );
        let read = |endpoint: &ProviderEndpointConfig| {
            listings
                .found_of("local", endpoint, "alpha")
                .0
                .drops_earlier_reasoning
        };
        assert!(read(&endpoint).is_some());
        endpoint.api = Some(OpenAiApi::Responses);
        assert!(read(&endpoint).is_none());
        endpoint.api = Some(OpenAiApi::ChatCompletions);
        assert!(read(&endpoint).is_some());
    }

    /// The owner's default stays offered when its listing re-types it as a
    /// model that answers no chat, and the rest of the listing is served as
    /// read.
    #[test]
    fn the_default_stays_offered_when_its_listing_says_it_answers_no_chat() {
        let mut listings = listed(&["alpha", "beta"]);
        listings.providers.get_mut("local").unwrap().models.insert(
            "alpha".into(),
            ListedModel {
                listed: ListedCapabilities {
                    answers_chat: Some(false),
                    ..ListedCapabilities::default()
                },
                missing: false,
            },
        );
        let mut models = catalogue(&[], listings);
        models.default = "local/alpha".into();
        models.serve(&providers("http://a/v1"));
        assert!(models.entries["local/alpha"].missing_from_listing);
        assert!(!models.entries["local/beta"].missing_from_listing);
    }

    /// A default no listing names, the listings lost or unreadable, is
    /// served under its listing key marked missing, so the configuration
    /// still loads; one naming no configured provider is not.
    #[test]
    fn a_default_no_listing_names_is_served_marked_missing() {
        let mut models = catalogue(&[], ModelListings::default());
        models.default = "local/only-listed".into();
        models.serve(&providers("http://a/v1"));
        let served = &models.entries["local/only-listed"];
        assert_eq!(
            (served.provider_id.as_str(), served.model_id.as_str()),
            ("local", "only-listed")
        );
        assert!(served.missing_from_listing && served.from_listing);

        models.default = "elsewhere/model".into();
        models.serve(&providers("http://a/v1"));
        assert!(!models.entries.contains_key("elsewhere/model"));
    }

    /// A default key two providers could have written, `local`'s
    /// `sub/alpha` or `local/sub`'s `alpha`, is not served by a guess when
    /// no listing names it; the load refuses it, naming both readings.
    #[test]
    fn a_default_key_two_providers_could_have_written_is_not_guessed() {
        let mut both = providers("http://a/v1");
        both.entries
            .insert("local/sub".into(), provider("http://b/v1"));
        let mut config = crate::ResolvedConfig {
            providers: both.clone(),
            models: catalogue(&[], ModelListings::default()),
            ..Default::default()
        };
        let mut unrelated = row("unrelated");
        unrelated.aliases = vec!["local/sub/alpha".into()];
        config.models.entries.insert("unrelated".into(), unrelated);
        config.models.default = "local/sub/alpha".into();
        config.models.serve(&both);
        assert!(!config.models.entries.contains_key("local/sub/alpha"));
        let problems = crate::validation::validate_resolved_catalog_references(
            &config,
            std::path::Path::new("config.toml"),
        );
        let message = problems
            .iter()
            .map(ToString::to_string)
            .find(|message| message.contains("models.default"))
            .expect("the default is refused");
        assert!(
            message.contains("'local''s model 'sub/alpha'")
                && message.contains("'local/sub''s model 'alpha'"),
            "{message}"
        );

        // Whichever provider's listing names the key, the listing does not
        // decide the model: the default is refused all the same.
        let refused = |config: &crate::ResolvedConfig| {
            crate::validation::validate_resolved_catalog_references(
                config,
                std::path::Path::new("config.toml"),
            )
            .iter()
            .any(|problem| problem.field_path.as_deref() == Some("models.default"))
        };
        for (lister, model_id) in [("local/sub", "alpha"), ("local", "sub/alpha")] {
            let mut listings = ModelListings::default();
            let endpoint = both.entries[lister].clone();
            listings.follow(lister, &endpoint, [(model_id.to_owned(), named("A"))]);
            config.models.listings = listings;
            config.models.serve(&both);
            assert!(config.models.entries.contains_key("local/sub/alpha"));
            assert!(refused(&config), "listed by {lister}");
            config.models.light = "local/sub/alpha".into();
            assert!(
                crate::validation::validate_resolved_catalog_references(
                    &config,
                    std::path::Path::new("config.toml"),
                )
                .iter()
                .any(|problem| problem.field_path.as_deref() == Some("models.light")),
                "the Light work model likewise, listed by {lister}"
            );
            config.models.light.clear();
        }

        // A row of the owner's says which model it is, whatever is listed.
        config.models.entries.insert("local/sub/alpha".into(), {
            let mut row = row("alpha");
            row.provider_id = "local/sub".into();
            row
        });
        config.models.serve(&both);
        let served = &config.models.entries["local/sub/alpha"];
        assert_eq!(
            (served.provider_id.as_str(), served.model_id.as_str()),
            ("local/sub", "alpha")
        );
        assert!(!refused(&config));

        // A diagnosis setting naming such a key is refused the same way.
        config.models.entries.remove("local/sub/alpha");
        config.models.default.clear();
        config.runtime.context.diagnosis_reader_model = Some("local/sub/alpha".into());
        config.models.serve(&both);
        let problems = crate::validation::validate_resolved_catalog_references(
            &config,
            std::path::Path::new("config.toml"),
        );
        assert!(
            problems.iter().any(|problem| {
                problem.field_path.as_deref() == Some("context.diagnosis_reader_model")
            }),
            "{problems:?}"
        );
    }

    /// With no default of the owner's, Swage settles one from what is
    /// offered: its earlier choice while offered, else the first by key.
    #[test]
    fn an_automatic_default_is_settled_from_what_is_offered() {
        let mut models = catalogue(&[], listed(&["beta", "alpha"]));
        models.serve(&providers("http://a/v1"));
        assert_eq!(models.settle_automatic_default(None), Some("local/alpha"));
        assert!(models.default_is_automatic());

        models.listings.settled_default = Some("local/beta".into());
        assert_eq!(models.settle_automatic_default(None), Some("local/beta"));

        models.listings.settled_default = Some("local/gone".into());
        assert_eq!(models.settle_automatic_default(None), Some("local/alpha"));

        let mut empty = catalogue(&[], ModelListings::default());
        assert_eq!(empty.settle_automatic_default(None), None);
        assert!(empty.default.is_empty() && !empty.default_is_automatic());
    }

    #[test]
    fn a_model_its_listing_says_answers_no_chat_is_offered_only_by_a_row() {
        let mut listings = ModelListings::default();
        let endpoint = ListingEndpoint::of(&provider("http://local"));
        listings.providers.insert(
            "local".into(),
            ProviderListing {
                endpoint,
                models: BTreeMap::from([
                    ("chat".to_owned(), ListedModel::default()),
                    (
                        "asr".to_owned(),
                        ListedModel {
                            listed: ListedCapabilities {
                                answers_chat: Some(false),
                                ..ListedCapabilities::default()
                            },
                            missing: false,
                        },
                    ),
                ]),
            },
        );
        let mut models = catalogue(&[], listings.clone());
        models.serve(&providers("http://local"));
        let mut offered = models.entries.keys().cloned().collect::<Vec<_>>();
        offered.sort();
        assert_eq!(offered, ["local/chat"]);
        assert!(models.withheld.is_empty());

        // The owner's own row for it stands.
        let mut models = catalogue(&[("dictation", row("asr"))], listings);
        models.serve(&providers("http://local"));
        assert!(models.entries.contains_key("dictation"));
    }

    #[test]
    fn every_listed_model_is_offered_and_an_owner_row_takes_its_listing() {
        let mut models = catalogue(&[("mine", row("alpha"))], listed(&["alpha", "beta"]));
        models.serve(&providers("http://a/v1"));

        assert_eq!(models.entries["mine"].listed, named("ALPHA"));
        assert!(!models.entries["mine"].from_listing);
        let beta = &models.entries["local/beta"];
        assert!(beta.from_listing && beta.sets_nothing_of_its_own());
        assert_eq!(beta.listed, named("BETA"));
        assert!(
            !models.entries.contains_key("local/alpha"),
            "a model an owner row names is offered under the owner's key alone"
        );
    }

    #[test]
    fn the_default_stays_offered_marked_missing_once_its_listing_drops_it() {
        let mut listings = listed(&["alpha", "beta"]);
        listings.follow(
            "local",
            &provider("http://a/v1"),
            [("beta".to_owned(), named("BETA"))],
        );
        let mut models = catalogue(&[], listings);
        models.default = "local/alpha".into();
        models.serve(&providers("http://a/v1"));

        let alpha = &models.entries["local/alpha"];
        assert!(alpha.missing_from_listing && alpha.from_listing);
        models.default.clear();
        models.serve(&providers("http://a/v1"));
        assert!(
            !models.entries.contains_key("local/alpha"),
            "a dropped model nothing names is no longer offered"
        );
    }

    #[test]
    fn a_switched_off_model_is_withheld_with_its_settings_and_not_offered_from_the_listing() {
        let off = ModelEndpointConfig {
            offered: false,
            aliases: vec!["b".into()],
            ..row("beta")
        };
        let mut models = catalogue(&[("local/beta", off)], listed(&["beta"]));
        models.serve(&providers("http://a/v1"));

        assert!(models.entries.is_empty());
        assert_eq!(models.withheld["local/beta"].aliases, ["b"]);
        assert_eq!(models.withheld["local/beta"].listed, named("BETA"));
    }

    #[test]
    fn serving_again_after_a_listing_drops_a_model_removes_only_what_the_listing_supplied() {
        let mut models = catalogue(&[("mine", row("alpha"))], listed(&["alpha", "beta"]));
        let reached = providers("http://a/v1");
        models.serve(&reached);
        models.listings.follow(
            "local",
            &provider("http://a/v1"),
            [("gamma".to_owned(), named("GAMMA"))],
        );
        models.serve(&reached);

        assert!(!models.entries.contains_key("local/beta"));
        assert!(models.entries.contains_key("local/gamma"));
        assert!(models.entries["mine"].missing_from_listing);
        assert_eq!(
            models.entries["mine"].listed,
            named("ALPHA"),
            "an owner row keeps what its model was last listed with"
        );

        models.listings.follow(
            "local",
            &provider("http://a/v1"),
            [("beta".to_owned(), named("BETA"))],
        );
        models.serve(&reached);
        assert!(models.entries.contains_key("local/beta"));
    }

    #[test]
    fn settings_are_kept_for_a_switched_off_model_and_one_a_listing_dropped() {
        let off = ModelEndpointConfig {
            offered: false,
            ..row("beta")
        };
        let mut models = catalogue(
            &[("mine", row("alpha")), ("off", off)],
            listed(&["beta", "gamma"]),
        );
        let reached = providers("http://a/v1");
        models.serve(&reached);
        models
            .listings
            .follow("local", &provider("http://a/v1"), []);
        models.serve(&reached);

        assert!(models.entries.keys().all(|key| key == "mine"));
        assert_eq!(
            models.keys_with_settings(),
            HashSet::from(["mine", "off", "local/beta", "local/gamma"].map(str::to_owned)),
            "the withheld row and every model the listing named keep their settings"
        );
    }

    #[test]
    fn an_owner_model_a_listing_just_read_does_not_name_is_missing_from_it() {
        let mut models = catalogue(&[("mine", row("alpha"))], ModelListings::default());
        let reached = providers("http://a/v1");
        models.serve(&reached);
        assert!(
            !models.entries["mine"].missing_from_listing,
            "no listing has been read"
        );

        let changes = models
            .listings
            .follow("local", &provider("http://a/v1"), []);
        assert_eq!(
            changes,
            [ListingChange::FirstRead],
            "an empty first listing is still a change to save"
        );
        models.serve(&reached);
        assert!(models.entries["mine"].missing_from_listing);

        models.listings.follow(
            "local",
            &provider("http://a/v1"),
            [("beta".to_owned(), named("BETA"))],
        );
        models.serve(&reached);
        assert!(models.entries["mine"].missing_from_listing);
    }

    #[test]
    fn a_listing_from_another_endpoint_serves_nothing() {
        let mut models = catalogue(&[("mine", row("alpha"))], listed(&["alpha", "beta"]));
        models.serve(&providers("http://elsewhere/v1"));

        assert_eq!(models.entries.len(), 1);
        assert!(models.entries["mine"].listed.is_empty());
    }

    #[test]
    fn following_a_listing_reports_each_change_and_a_new_endpoint_starts_afresh() {
        let mut listings = listed(&["alpha", "beta"]);
        let changes = listings.follow(
            "local",
            &provider("http://a/v1"),
            [
                ("alpha".to_owned(), named("ALPHA")),
                ("gamma".to_owned(), named("GAMMA")),
            ],
        );
        assert_eq!(
            changes,
            [
                ListingChange::Missing("beta".into()),
                ListingChange::Added("gamma".into())
            ]
        );
        assert!(
            listings
                .follow(
                    "local",
                    &provider("http://a/v1"),
                    [
                        ("alpha".to_owned(), named("ALPHA")),
                        ("gamma".to_owned(), named("GAMMA")),
                    ],
                )
                .is_empty()
        );

        listings.follow("local", &provider("http://b/v1"), []);
        assert!(listings.providers["local"].models.is_empty());
    }

    #[test]
    fn saved_listings_load_back_and_an_absent_file_holds_none() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            ModelListings::load(root.path()).unwrap(),
            ModelListings::default()
        );
        let listings = listed(&["alpha"]);
        std::fs::write(ModelListings::path(root.path()), listings.to_json()).unwrap();
        assert_eq!(ModelListings::load(root.path()).unwrap(), listings);

        std::fs::write(ModelListings::path(root.path()), "not json").unwrap();
        assert!(ModelListings::load(root.path()).is_err());
    }
}
