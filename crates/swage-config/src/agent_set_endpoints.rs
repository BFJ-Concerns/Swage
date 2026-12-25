//! Which service addresses an agent set, kept apart from the configuration
//! the owner wrote.
//!
//! A service endpoint is an address the gateway itself calls because a
//! setting names it: a provider's `base_url`, read for its model listing
//! and sent every model turn, and the search backend's `base_url`. The
//! owner may point one anywhere, a model server on this machine or their
//! network included. An agent allowed to change settings may set one too,
//! and an address an agent set is called only where it is public, so that
//! an agent cannot have the gateway call the machine's own services, the
//! network behind it or a cloud metadata address on its behalf.
//!
//! [`AgentSetEndpoints`] is how the gateway knows which is which. It is
//! kept in [`AGENT_SET_ENDPOINTS_FILE`] beside the global `config.toml`,
//! which holds only what was chosen and not who chose it, and it is written
//! only by the gateway, as it saves a change an agent made. It holds, for
//! each setting an agent set, the address the agent gave it:
//!
//! - a setting is named by its dotted path in the Settings document
//!   ([`provider_address_setting`], [`SEARCH_ADDRESS_SETTING`]);
//! - a setting holds one address once a save is complete. While a save
//!   that moves an agent's address is being written it holds both, the
//!   address `config.toml` still names and the one it is about to
//!   ([`AgentSetEndpoints::including`]), so a save stopped between the two
//!   files leaves neither called as the owner's;
//! - an entry speaks only for the addresses it holds. Once the setting holds
//!   another address, whoever wrote it and by whatever route, a hand edit
//!   of `config.toml` included, the entry says nothing
//!   ([`AgentSetEndpoints::retain_current`] drops it at the next save);
//! - a setting with no entry was set by the owner, so a data root that has
//!   no such file holds only the owner's choices.
//!
//! An agent may name another path on a server the owner's service is at,
//! and may do it to that service itself, which leaves no address of the
//! owner's there. The record then keeps the server's origin beside the
//! agent's address ([`AgentSetEndpoints::keep_owners_origins`]), so the
//! service the owner runs there stays within reach. Only an agent's change
//! keeps one: where the owner takes their own service away, an address an
//! agent left there is the agent's alone.
//!
//! A loaded configuration carries the record
//! (`ResolvedConfig::agent_set_endpoints`), so a caller about to reach an
//! endpoint asks the configuration it is running under who chose it
//! ([`ResolvedConfig::provider_endpoint_chosen_by`],
//! [`ResolvedConfig::search_endpoint_chosen_by`]) and hands the answer to
//! what makes the call (`swage_provider::endpoint_reach`).
//!
//! A file that cannot be read fails the configuration load, naming the
//! file. Taking it for empty would call every address as the owner's own.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{ConfigProblem, ConfigProblemKind};
use crate::model::{ProviderEndpointConfig, ResolvedConfig, SearchProviderConfig};

/// The file, beside the global `config.toml`, that holds every service
/// address an agent set.
pub const AGENT_SET_ENDPOINTS_FILE: &str = "agent-set-endpoints.json";

/// The setting that holds the search backend's address.
pub const SEARCH_ADDRESS_SETTING: &str = "tools.search.base_url";

/// The setting that holds the address of the provider `provider_id`.
pub fn provider_address_setting(provider_id: &str) -> String {
    format!("providers.{provider_id}.base_url")
}

/// Who chose the address a service endpoint is called at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointChosenBy {
    /// The owner: in Settings, in `config.toml`, or by leaving a default.
    Person,
    /// An agent, through a settings change it was allowed to make.
    Agent,
    /// An agent, at the scheme, host and port of a service the owner set,
    /// or of one an agent has since moved along the same server: reached
    /// wherever the owner's service there is, but still the agent's choice
    /// in everything else, a secret the owner granted included.
    AgentAtPersonsOrigin,
}

impl EndpointChosenBy {
    /// Whether an agent chose the address, wherever it may be reached.
    pub fn by_an_agent(self) -> bool {
        self != Self::Person
    }
}

/// The addresses an agent gave each setting it set, keyed by the setting,
/// and the owner's origins those addresses are at.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AgentSetEndpoints {
    #[serde(default)]
    pub addresses: BTreeMap<String, BTreeSet<String>>,
    /// For a setting that holds an agent's address, the origin the owner's
    /// own service was at when an agent's change left no address of the
    /// owner's there.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub owners_origins: BTreeMap<String, BTreeSet<String>>,
}

impl AgentSetEndpoints {
    pub fn path(root: &Path) -> PathBuf {
        root.join(AGENT_SET_ENDPOINTS_FILE)
    }

    /// Read the record kept under `root`; an absent file holds nothing.
    pub fn load(root: &Path) -> Result<Self, ConfigProblem> {
        let path = Self::path(root);
        let problem = |message: String| ConfigProblem {
            file_path: path.clone(),
            field_path: None,
            kind: ConfigProblemKind::DiscoveryError { message },
        };
        match std::fs::read_to_string(&path) {
            Ok(body) => serde_json::from_str(&body).map_err(|error| {
                problem(format!(
                    "the record of the service addresses agents set cannot be read ({error}). \
                     Every address is called as the owner's own once this file is removed"
                ))
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(problem(format!(
                "failed to read the record of the service addresses agents set: {error}"
            ))),
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("agent-set endpoints serialise as JSON")
    }

    pub fn is_empty(&self) -> bool {
        self.addresses.is_empty() && self.owners_origins.is_empty()
    }

    /// Record that an agent gave `setting` the address `address`, in place
    /// of any it gave the setting before.
    pub fn agent_set(&mut self, setting: impl Into<String>, address: impl Into<String>) {
        self.addresses
            .insert(setting.into(), BTreeSet::from([address.into()]));
    }

    /// The record holding everything `self` and `other` hold, for the
    /// moment a configuration is being moved from the one to the other:
    /// an address either holds stays the agent's until the move is done.
    pub fn including(&self, other: &Self) -> Self {
        let mut both = self.clone();
        for (held, added) in [
            (&mut both.addresses, &other.addresses),
            (&mut both.owners_origins, &other.owners_origins),
        ] {
            for (setting, values) in added {
                held.entry(setting.clone())
                    .or_default()
                    .extend(values.iter().cloned());
            }
        }
        both
    }

    /// Keep within reach the servers of the owner's that an agent's change
    /// from `before` to `after` leaves only the agent's addresses at: each
    /// address this record holds in `after` whose origin the gateway called
    /// for the owner in `before`, and calls for the owner by no address of
    /// theirs in `after`.
    pub fn keep_owners_origins(&mut self, before: &ResolvedConfig, after: &ResolvedConfig) {
        let called_before = before.owners_origins();
        let endpoints = after.service_endpoints();
        let still_the_owners: BTreeSet<String> = endpoints
            .iter()
            .filter(|(setting, address)| !self.holds(setting, address))
            .filter_map(|(_, address)| origin(address))
            .collect();
        for (setting, address) in endpoints {
            if !self.holds(&setting, address) {
                continue;
            }
            if let Some(at) = origin(address)
                && called_before.contains(&at)
                && !still_the_owners.contains(&at)
            {
                self.owners_origins.entry(setting).or_default().insert(at);
            }
        }
    }

    /// Drop what is recorded of `setting`: the owner has taken the address
    /// it holds as their own.
    pub fn forget(&mut self, setting: &str) {
        self.addresses.remove(setting);
        self.owners_origins.remove(setting);
    }

    /// Whether an agent gave `setting` the address `address`.
    pub fn holds(&self, setting: &str, address: &str) -> bool {
        self.addresses
            .get(setting)
            .is_some_and(|set| set.contains(address))
    }

    /// Keep only the entries `config` still bears out: a setting removed,
    /// or holding another address, is no longer the agent's, and an origin
    /// of the owner's is kept only for an agent's address that is at it.
    pub fn retain_current(&mut self, config: &ResolvedConfig) {
        let current = config.service_endpoints();
        self.addresses.retain(|setting, addresses| {
            addresses.retain(|address| {
                current
                    .iter()
                    .any(|(held, at)| held == setting && at == address)
            });
            !addresses.is_empty()
        });
        let addresses = &self.addresses;
        self.owners_origins.retain(|setting, origins| {
            origins.retain(|at| {
                addresses.get(setting).is_some_and(|set| {
                    set.iter()
                        .any(|address| origin(address).as_ref() == Some(at))
                })
            });
            !origins.is_empty()
        });
    }
}

impl ResolvedConfig {
    /// Every service address this configuration sets, each with the setting
    /// that holds it. A provider left at its protocol's own address sets
    /// none.
    pub fn service_endpoints(&self) -> Vec<(String, &str)> {
        let providers = self.providers.entries.iter().filter_map(|(id, provider)| {
            let address = provider.base_url.as_deref()?;
            Some((provider_address_setting(id), address))
        });
        let search = self
            .runtime
            .tools
            .search
            .as_ref()
            .map(|search| (SEARCH_ADDRESS_SETTING.to_owned(), search.base_url.as_str()));
        providers.chain(search).collect()
    }

    /// The origins the gateway calls for the owner: of each address the owner
    /// set, and of each service of theirs an agent has since moved along the
    /// same server ([`AgentSetEndpoints::keep_owners_origins`]).
    fn owners_origins(&self) -> BTreeSet<String> {
        let record = &self.agent_set_endpoints;
        self.service_endpoints()
            .iter()
            .filter(|(setting, address)| !record.holds(setting, address))
            .filter_map(|(_, address)| origin(address))
            .chain(record.owners_origins.values().flatten().cloned())
            .collect()
    }

    /// Whether the gateway already calls the scheme, host and port of
    /// `address` for the owner, wherever they lead.
    pub fn owner_calls_origin_of(&self, address: &str) -> bool {
        origin(address).is_some_and(|at| self.owners_origins().contains(&at))
    }

    /// Who chose `address`, the address `setting` holds or is about to.
    ///
    /// An agent chose it where the record holds it for that setting
    /// ([`AgentSetEndpoints::holds`]). Where the owner has given some
    /// service an address of the same origin, the gateway already calls
    /// that scheme, host and port for the owner
    /// ([`Self::owner_calls_origin_of`]), so a second service there
    /// is reached as the first is and an agent can add a provider beside a
    /// local one the owner runs ([`EndpointChosenBy::AgentAtPersonsOrigin`]).
    /// The address stays the agent's otherwise: trusting a host and port
    /// for one service does not trust whatever an agent names there with
    /// what the owner granted another.
    pub fn endpoint_chosen_by(&self, setting: &str, address: &str) -> EndpointChosenBy {
        if !self.agent_set_endpoints.holds(setting, address) {
            return EndpointChosenBy::Person;
        }
        if self.owner_calls_origin_of(address) {
            EndpointChosenBy::AgentAtPersonsOrigin
        } else {
            EndpointChosenBy::Agent
        }
    }

    /// Who chose the address `provider`, configured as `provider_id`, is
    /// called at.
    pub fn provider_endpoint_chosen_by(
        &self,
        provider_id: &str,
        provider: &ProviderEndpointConfig,
    ) -> EndpointChosenBy {
        provider
            .base_url
            .as_deref()
            .map_or(EndpointChosenBy::Person, |address| {
                self.endpoint_chosen_by(&provider_address_setting(provider_id), address)
            })
    }

    /// Who chose the address the search backend `search` is called at.
    pub fn search_endpoint_chosen_by(&self, search: &SearchProviderConfig) -> EndpointChosenBy {
        self.endpoint_chosen_by(SEARCH_ADDRESS_SETTING, &search.base_url)
    }
}

/// The scheme, host and port `address` names; `None` where it names none.
fn origin(address: &str) -> Option<String> {
    let origin = url::Url::parse(address.trim()).ok()?.origin();
    origin.is_tuple().then(|| origin.ascii_serialization())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Protocol;

    fn provider(base_url: &str) -> ProviderEndpointConfig {
        ProviderEndpointConfig {
            protocol: Protocol::OpenAi,
            base_url: Some(base_url.to_owned()),
            ..ProviderEndpointConfig::default()
        }
    }

    fn config(providers: &[(&str, &str)], agent_set: &[(&str, &str)]) -> ResolvedConfig {
        let mut config = ResolvedConfig::default();
        for (id, base_url) in providers {
            config
                .providers
                .entries
                .insert((*id).to_owned(), provider(base_url));
        }
        for (id, base_url) in agent_set {
            config
                .agent_set_endpoints
                .agent_set(provider_address_setting(id), *base_url);
        }
        config
    }

    fn chosen_by(config: &ResolvedConfig, id: &str) -> EndpointChosenBy {
        config.provider_endpoint_chosen_by(id, &config.providers.entries[id])
    }

    #[test]
    fn an_entry_speaks_only_for_the_address_it_holds() {
        let mut config = config(
            &[
                ("probe", "https://models.example/v1"),
                ("own", "http://127.0.0.1:11434/v1"),
            ],
            &[("probe", "https://models.example/v1")],
        );
        assert_eq!(chosen_by(&config, "probe"), EndpointChosenBy::Agent);
        assert_eq!(chosen_by(&config, "own"), EndpointChosenBy::Person);

        // The owner points the provider elsewhere: the entry no longer
        // speaks for it, and the next save drops it.
        config.providers.entries.get_mut("probe").unwrap().base_url =
            Some("https://elsewhere.example/v1".to_owned());
        assert_eq!(chosen_by(&config, "probe"), EndpointChosenBy::Person);
        let mut record = config.agent_set_endpoints.clone();
        record.retain_current(&config);
        assert!(record.is_empty());
    }

    #[test]
    fn an_agents_address_at_an_origin_the_owner_uses_is_reached_as_the_owners_is() {
        let config = config(
            &[
                ("own", "http://127.0.0.1:11434/v1"),
                ("beside", "http://127.0.0.1:11434/other"),
                ("another-port", "http://127.0.0.1:8080/v1"),
            ],
            &[
                ("beside", "http://127.0.0.1:11434/other"),
                ("another-port", "http://127.0.0.1:8080/v1"),
            ],
        );
        assert_eq!(
            chosen_by(&config, "beside"),
            EndpointChosenBy::AgentAtPersonsOrigin
        );
        assert_eq!(chosen_by(&config, "own"), EndpointChosenBy::Person);
        assert_eq!(chosen_by(&config, "another-port"), EndpointChosenBy::Agent);
    }

    #[test]
    fn a_service_an_agent_moves_along_the_owners_server_stays_within_reach() {
        let first = "http://127.0.0.1:11434/v1";
        let second = "http://127.0.0.1:11434/v2";
        let third = "http://127.0.0.1:11434/v3";
        let before = config(&[("own", first)], &[]);

        let mut moved = config(&[("own", second)], &[("own", second)]);
        assert_eq!(chosen_by(&moved, "own"), EndpointChosenBy::Agent);
        let mut record = moved.agent_set_endpoints.clone();
        record.keep_owners_origins(&before, &moved);
        record.retain_current(&moved);
        moved.agent_set_endpoints = record;
        assert_eq!(
            chosen_by(&moved, "own"),
            EndpointChosenBy::AgentAtPersonsOrigin
        );
        assert!(moved.owner_calls_origin_of(third));

        // A later change by an agent, under another name, finds it so too.
        let mut renamed = config(&[("mine", third)], &[("mine", third)]);
        let mut record = moved
            .agent_set_endpoints
            .including(&renamed.agent_set_endpoints);
        record.keep_owners_origins(&moved, &renamed);
        record.retain_current(&renamed);
        assert_eq!(
            record.owners_origins.keys().collect::<Vec<_>>(),
            ["providers.mine.base_url"]
        );
        renamed.agent_set_endpoints = record;
        assert_eq!(
            chosen_by(&renamed, "mine"),
            EndpointChosenBy::AgentAtPersonsOrigin
        );

        // Once the setting leads elsewhere, the origin goes with it.
        let elsewhere = "http://127.0.0.1:8080/v1";
        let away = config(&[("mine", elsewhere)], &[("mine", elsewhere)]);
        let mut record = renamed
            .agent_set_endpoints
            .including(&away.agent_set_endpoints);
        record.keep_owners_origins(&renamed, &away);
        record.retain_current(&away);
        assert_eq!(record, away.agent_set_endpoints);
    }

    #[test]
    fn an_origin_the_owner_still_calls_is_not_kept_apart() {
        let own = ("own", "http://127.0.0.1:11434/v1");
        let beside = ("beside", "http://127.0.0.1:11434/other");
        let before = config(&[own], &[]);
        let after = config(&[own, beside], &[beside]);
        let mut record = after.agent_set_endpoints.clone();
        record.keep_owners_origins(&before, &after);
        assert_eq!(record, after.agent_set_endpoints);
    }

    #[test]
    fn a_save_moving_an_agents_address_holds_both_until_it_is_done() {
        let before = config(
            &[("probe", "https://first.example/v1")],
            &[("probe", "https://first.example/v1")],
        );
        let after = config(
            &[("probe", "https://second.example/v1")],
            &[("probe", "https://second.example/v1")],
        );
        let while_writing = before
            .agent_set_endpoints
            .including(&after.agent_set_endpoints);
        for config in [&before, &after] {
            let mut stopped = config.clone();
            stopped.agent_set_endpoints = while_writing.clone();
            assert_eq!(chosen_by(&stopped, "probe"), EndpointChosenBy::Agent);
        }

        let mut done = while_writing;
        done.retain_current(&after);
        assert_eq!(done, after.agent_set_endpoints);
    }

    #[test]
    fn the_record_loads_back_and_an_unreadable_one_fails_the_load() {
        let root = tempfile::tempdir().unwrap();
        assert!(AgentSetEndpoints::load(root.path()).unwrap().is_empty());

        let mut record = AgentSetEndpoints::default();
        record.agent_set(SEARCH_ADDRESS_SETTING, "https://search.example");
        std::fs::write(AgentSetEndpoints::path(root.path()), record.to_json()).unwrap();
        assert_eq!(AgentSetEndpoints::load(root.path()).unwrap(), record);
        let loaded = crate::resolve::load_running_config_from(root.path()).unwrap();
        assert_eq!(loaded.agent_set_endpoints, record);

        std::fs::write(AgentSetEndpoints::path(root.path()), "{").unwrap();
        let error = crate::resolve::load_running_config_from(root.path()).unwrap_err();
        assert!(error.to_string().contains(AGENT_SET_ENDPOINTS_FILE));
    }
}
