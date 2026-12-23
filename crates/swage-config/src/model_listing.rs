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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{ConfigProblem, ConfigProblemKind};
use crate::model::{
    ListedCapabilities, ModelCatalogConfig, ModelEndpointConfig, Protocol, ProviderCatalogConfig,
    ProviderEndpointConfig,
};

/// The file, beside the global `config.toml`, that holds every provider's
/// last-read model listing.
pub const MODEL_LISTINGS_FILE: &str = "model-listings.json";

/// The catalogue key a model offered by its provider's listing alone takes.
pub fn listing_key(provider_id: &str, model_id: &str) -> String {
    format!("{provider_id}/{model_id}")
}

/// What every provider's endpoint offered when its listing was last read,
/// keyed by provider id, and the default model Swage chose from it.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelListings {
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderListing>,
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

/// What makes two provider entries reach the same listing: the same
/// protocol, address, adapter and credential.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
}

impl ListingEndpoint {
    pub fn of(provider: &ProviderEndpointConfig) -> Self {
        Self {
            protocol: provider.protocol.clone(),
            base_url: provider.base_url.clone(),
            adapter: provider.adapter.clone(),
            api_key_secret_ref: provider.api_key_secret_ref.clone(),
            api_key_env: provider.api_key_env.clone(),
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

    /// Keep only the listings still read from the endpoint their provider
    /// reaches; a provider removed, or pointed elsewhere, has its listing
    /// read afresh.
    pub fn retain_current(&mut self, providers: &HashMap<String, ProviderEndpointConfig>) {
        self.providers.retain(|provider_id, listing| {
            providers
                .get(provider_id)
                .is_some_and(|provider| listing.endpoint == ListingEndpoint::of(provider))
        });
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
                entries.insert(
                    key,
                    ModelEndpointConfig {
                        provider_id: provider_id.clone(),
                        model_id: model_id.clone(),
                        listed: model.listed.clone(),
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
            entries.insert(
                self.default.clone(),
                ModelEndpointConfig {
                    provider_id: (*provider_id).to_owned(),
                    model_id: (*model_id).to_owned(),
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
