//! Which model connection something learnt of a model belongs to.
//!
//! What a model takes is learnt by asking it, or by being refused, and holds
//! only where it was learnt: on that server, for that account, over that
//! API. A [`ModelConnection`] names the place. Two are equal exactly when a
//! request to one could have been a request to the other, so whatever is
//! kept against one is found again by equality and by nothing else: no
//! provider's name, since two names can reach one account and one name can
//! come to reach another, and no count of changes, since a change to one key
//! says nothing of the rest.
//!
//! The parts are learnt at different times.
//!
//! - **The server** is known from the configuration.
//! - **The account** is known once the provider's key has been read. A
//!   configuration names the place a key is kept, and the key there can be
//!   replaced, so an account is named by a [`KeyMark`] of the key itself. A
//!   provider whose key cannot be read has no connection: nothing can be
//!   asked of it, and there is nothing to keep.
//! - **The API** is known at once where the protocol or a person settles it,
//!   and otherwise once the model has been asked. Until then it is `None`,
//!   and only what is held about that question belongs to the connection.
//!   Once the model has answered, [`ModelConnection::over`] names the
//!   connection every later answer belongs to.
//!
//! How long something lasts follows from what it is kept against.
//!
//! - **Held while the gateway runs**: against the connection. A replaced key,
//!   another address or another API is another connection, which starts with
//!   nothing, and what was held for the first can no longer reach it.
//! - **Saved**: beside the [`ListingEndpoint`](crate::ListingEndpoint) and
//!   with the [`KeyMark`] of the key it was learnt with. A configuration is
//!   loaded without reading any key, so a load can compare the endpoint
//!   alone; what reads the key compares the mark, and drops what another
//!   key's account was found to do before anything is served by it.
//! - **Learnt by work that takes a while**: such work names its connection
//!   once, from the key it goes on to send, and keeps what it found only
//!   where the connection the next request would use, named afresh, is still
//!   [described by](ModelConnection::is_described_by) it.
//!
//! A provider's own listing is no such thing. It is read again every sweep
//! and replaced whole, so it is kept for its `ListingEndpoint` alone.

use serde::{Deserialize, Serialize};

use crate::model::{
    CapabilitySource, ModelEndpointConfig, OpenAiApi, Protocol, ProviderEndpointConfig,
};
use crate::model_listing::CheckApi;

/// Tells one key from another without holding either. The gateway makes it
/// under a secret of the installation's own, so a mark in a file or a log
/// cannot be tested against guesses at the key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct KeyMark(String);

impl KeyMark {
    /// The mark whose keyed digest of the key is `digest`. Never pass a
    /// plain digest, which a guess at the key can be tested against.
    pub fn from_keyed_digest(digest: &[u8]) -> Self {
        Self(digest.iter().map(|byte| format!("{byte:02x}")).collect())
    }
}

/// Where a provider's requests go. It has no `Debug`, since an address can
/// carry a credential of its own.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ModelServer {
    protocol: Protocol,
    route_prefix: String,
    adapter: Option<String>,
}

impl ModelServer {
    fn of(endpoint: &ProviderEndpointConfig) -> Self {
        Self {
            // One server can speak both of OpenAI's APIs. Which of them is
            // spoken is the connection's to say. OpenRouter also uses
            // the Chat Completions route at its configured address.
            protocol: match &endpoint.protocol {
                Protocol::OpenAiResponses | Protocol::OpenRouter => Protocol::OpenAi,
                protocol => protocol.clone(),
            },
            route_prefix: route_prefix(endpoint),
            adapter: match endpoint.protocol {
                Protocol::Plugin => endpoint.adapter.clone(),
                _ => None,
            },
        }
    }
}

/// Parse the address with the separator the adapter appends. Parsing a
/// bare origin first would insert a slash and equate /messages with
/// //messages. Plugin routes alone join with exactly one slash.
fn route_prefix(endpoint: &ProviderEndpointConfig) -> String {
    let base = endpoint.request_base_url();
    if endpoint.protocol.runs_installed_program() {
        return base.to_owned();
    }
    let base = match endpoint.protocol {
        Protocol::Plugin => base.trim_end_matches('/'),
        _ => base,
    };
    let prefix = format!("{base}/");
    let Ok(mut url) = url::Url::parse(&prefix) else {
        return prefix;
    };
    // Fragments never leave the client. Keep the delimiter where it
    // also prevents the appended route from reaching the server.
    if url.fragment().is_some() {
        url.set_fragment(Some(""));
    }
    url.into()
}

/// An account on a server: what a refused key is refused for, whichever
/// model was asked for.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ProviderAccount {
    pub server: ModelServer,
    /// The key requests carry, or `None` where they carry none.
    pub key: Option<KeyMark>,
}

impl ProviderAccount {
    /// The account used for a request, including one listing all models.
    pub fn of(endpoint: &ProviderEndpointConfig, key: Option<KeyMark>) -> Self {
        Self {
            server: ModelServer::of(endpoint),
            key,
        }
    }
}

/// One model on one account, over one API (see the module's documentation).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ModelConnection {
    pub account: ProviderAccount,
    /// The provider's own id for the model.
    pub model: String,
    /// `None` until the model has been asked which of OpenAI's APIs it
    /// answers.
    pub api: Option<CheckApi>,
}

impl ModelConnection {
    /// The connection to `model` on `endpoint` for requests that carry the
    /// key `key` marks, or none.
    pub fn of(
        endpoint: &ProviderEndpointConfig,
        model: &ModelEndpointConfig,
        key: Option<KeyMark>,
    ) -> Self {
        let api = match &endpoint.protocol {
            Protocol::OpenAi => endpoint
                .api
                .or_else(|| {
                    model
                        .served_api
                        .filter(|served| served.source == CapabilitySource::Check)
                        .map(|served| served.value)
                })
                .map(|api| Some(api).into()),
            protocol => Some(CheckApi::of(protocol)),
        };
        Self {
            account: ProviderAccount::of(endpoint, key),
            model: model.model_id.clone(),
            api,
        }
    }

    /// This model on this account, spoken to in `api`: the connection an
    /// adapter built for that API makes, or a model that has just answered
    /// is found to have.
    #[must_use]
    pub fn over(self, api: CheckApi) -> Self {
        Self {
            api: Some(api),
            ..self
        }
    }

    /// Whether what was found on `asked` holds for this connection, the one
    /// the next request will use. The API has to be the same too, unless
    /// this model has yet to be asked for it: then what `asked` found is the
    /// answer.
    pub fn is_described_by(&self, asked: &Self) -> bool {
        self.account == asked.account
            && self.model == asked.model
            && (self.api.is_none() || self.api == asked.api)
    }
}

impl CheckApi {
    /// The API of an adapter that speaks `served_over`, the protocol a
    /// model's requests are made in
    /// ([`served_over`](ModelEndpointConfig::served_over)).
    pub fn of(served_over: &Protocol) -> Self {
        match served_over {
            Protocol::OpenAi => Some(OpenAiApi::ChatCompletions),
            Protocol::OpenAiResponses => Some(OpenAiApi::Responses),
            _ => None,
        }
        .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Sourced;

    fn endpoint() -> ProviderEndpointConfig {
        ProviderEndpointConfig {
            base_url: Some("http://local/v1".into()),
            api_key_secret_ref: Some("secret://one".into()),
            ..ProviderEndpointConfig::default()
        }
    }

    fn model() -> ModelEndpointConfig {
        ModelEndpointConfig {
            provider_id: "local".into(),
            model_id: "chat".into(),
            ..ModelEndpointConfig::default()
        }
    }

    fn mark(digest: u8) -> Option<KeyMark> {
        Some(KeyMark::from_keyed_digest(&[digest; 48]))
    }

    #[test]
    fn account_aliases_follow_the_http_request_address() {
        let account = |address: &str, protocol| {
            ProviderAccount::of(
                &ProviderEndpointConfig {
                    protocol,
                    base_url: Some(address.into()),
                    ..endpoint()
                },
                mark(1),
            )
        };
        for protocol in [
            Protocol::OpenAi,
            Protocol::OpenRouter,
            Protocol::OpenAiResponses,
            Protocol::Anthropic,
            Protocol::Google,
        ] {
            let at = |address| account(address, protocol.clone());
            let original = at("https://api.example/v1");
            for alias in [
                "https://api.example:443/v1",
                "https://API.example/v1",
                "https://api.example/proxy/../v1",
            ] {
                assert!(original == at(alias), "{alias}");
            }
            assert!(at("http://api.example") == at("http://API.example:80"));
            assert!(at("http://api.example") != at("http://api.example/"));
            assert!(at("https://api.example/v1#a") == at("https://api.example/v1#b"));
            assert!(at("https://api.example/v1?route=a") != at("https://api.example/v1?route=b"));
            for different in [
                "https://api.example:8443/v1",
                "https://api.example/V1",
                "http://api.example/v1",
                "https://api.example/v1/",
                "https://other.example/v1",
            ] {
                assert!(original != at(different), "{different}");
            }
        }
    }

    #[test]
    fn plugin_routes_share_one_separator_but_keep_their_adapter() {
        let account = |url: &str, adapter: &str| {
            ProviderAccount::of(
                &ProviderEndpointConfig {
                    protocol: Protocol::Plugin,
                    base_url: Some(url.into()),
                    adapter: Some(adapter.into()),
                    ..endpoint()
                },
                mark(1),
            )
        };
        let original = account("https://proxy.example", "providers.first");
        assert!(original == account("https://PROXY.example:443/", "providers.first"));
        assert!(original != account("https://proxy.example", "providers.second"));
    }

    #[test]
    fn one_chat_endpoint_has_one_account_under_either_protocol_name() {
        let router = ProviderEndpointConfig {
            protocol: Protocol::OpenRouter,
            ..endpoint()
        };
        let chat = ProviderEndpointConfig {
            api: Some(OpenAiApi::ChatCompletions),
            ..endpoint()
        };
        let account = ModelConnection::of(&router, &model(), mark(1)).account;
        assert!(account == ModelConnection::of(&chat, &model(), mark(1)).account);
        assert!(account != ModelConnection::of(&chat, &model(), mark(2)).account);
        let moved = ProviderEndpointConfig {
            base_url: Some("http://other/v1".into()),
            ..chat
        };
        assert!(account != ModelConnection::of(&moved, &model(), mark(1)).account);
    }

    #[test]
    fn a_connection_is_what_a_request_reaches_and_never_what_it_is_called() {
        let connection = ModelConnection::of(&endpoint(), &model(), mark(1));

        let renamed = ProviderEndpointConfig {
            display_name: Some("Another name".into()),
            api_key_secret_ref: Some("secret://a-copy-of-one".into()),
            ..endpoint()
        };
        let elsewhere = ModelEndpointConfig {
            provider_id: "second".into(),
            ..model()
        };
        assert!(connection == ModelConnection::of(&renamed, &elsewhere, mark(1)));

        assert!(connection != ModelConnection::of(&endpoint(), &model(), mark(2)));
        assert!(connection != ModelConnection::of(&endpoint(), &model(), None));
        let moved = ProviderEndpointConfig {
            base_url: Some("http://other/v1".into()),
            ..endpoint()
        };
        assert!(connection != ModelConnection::of(&moved, &model(), mark(1)));
        let another = ModelEndpointConfig {
            model_id: "another".into(),
            ..model()
        };
        assert!(connection != ModelConnection::of(&endpoint(), &another, mark(1)));
    }

    #[test]
    fn the_api_is_open_until_the_model_answers_or_a_person_settles_it() {
        let open = ModelConnection::of(&endpoint(), &model(), mark(1));
        assert_eq!(open.api, None);

        let answered = |source| {
            let model = ModelEndpointConfig {
                served_api: Some(Sourced {
                    value: OpenAiApi::Responses,
                    source,
                }),
                ..model()
            };
            ModelConnection::of(&endpoint(), &model, mark(1))
        };
        // A model that was asked and gave no answer is still to answer.
        assert_eq!(answered(CapabilitySource::NotKnown).api, None);
        let found = answered(CapabilitySource::Check);
        assert!(found == open.clone().over(CheckApi::Responses));

        let settled = ProviderEndpointConfig {
            api: Some(OpenAiApi::ChatCompletions),
            ..endpoint()
        };
        let settled = ModelConnection::of(&settled, &model(), mark(1));
        assert_eq!(settled.api, Some(CheckApi::ChatCompletions));

        // The answer fills in an open question and contradicts no other.
        assert!(open.is_described_by(&found));
        assert!(found.is_described_by(&found));
        assert!(!settled.is_described_by(&found));
        assert!(!settled.is_described_by(&open));
        let replaced = ModelConnection::of(&endpoint(), &model(), mark(2));
        assert!(!replaced.is_described_by(&found));
    }

    #[test]
    fn a_provider_set_to_responses_is_the_same_server() {
        let responses = ProviderEndpointConfig {
            protocol: Protocol::OpenAiResponses,
            ..endpoint()
        };
        let asked = ModelConnection::of(&endpoint(), &model(), mark(1));
        assert!(
            ModelConnection::of(&responses, &model(), mark(1)) == asked.over(CheckApi::Responses)
        );
    }
}
