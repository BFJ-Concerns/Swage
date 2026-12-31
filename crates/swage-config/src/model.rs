use serde::{Deserialize, Serialize};

use std::collections::HashMap;
use std::path::PathBuf;
use swage_core::{ApprovalTimeoutPolicy, QuestionTimer};
use swage_protocol::client::question::QuestionKind;

// ---------------------------------------------------------------------------
// Resolved config model — fully merged output of the hierarchy
// ---------------------------------------------------------------------------

/// Network server settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    /// How requests from beyond loopback are gated: `token` (the shipped
    /// default) admits paired clients only, `warn` admits and logs, `off`
    /// admits. Loopback is never gated.
    pub access: AccessGateMode,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 3000,
            access: AccessGateMode::Token,
        }
    }
}

/// LLM provider protocol variant.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    /// OpenAI, or an endpoint compatible with it. As a provider's
    /// protocol it leaves open which of OpenAI's two APIs a model is spoken
    /// to in ([`ProviderEndpointConfig::api`]); as what serves a model
    /// ([`ModelEndpointConfig::served_over`]) it is Chat Completions.
    OpenAi,
    /// The OpenAI Responses API (`POST /v1/responses`). As a provider's
    /// protocol, every model on it is spoken to in that API, as one a
    /// release stored so always was.
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    #[default]
    Anthropic,
    Google,
    OpenRouter,
    Codex,
    /// Google's Antigravity CLI installed on this machine, on the sign-in it
    /// holds itself.
    Antigravity,
    /// Anthropic's Claude Code installed on this machine, on the Claude
    /// subscription it is signed in to itself.
    #[serde(rename = "claude-subscription")]
    ClaudeSubscription,
    /// An endpoint an installed plugin's provider adapter speaks for; the
    /// entry's `adapter` names it.
    Plugin,
}

/// What a provider does with a request that would carry its credential over
/// plain `http://` to an address that is not loopback. Loopback endpoints —
/// a local model server on this machine — are never plaintext in this sense:
/// the bytes do not leave the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlaintextCredentialPolicy {
    /// No request is sent: the provider refuses every call with the reason.
    Refuse,
    /// Requests are sent after one warning per provider in the audit record.
    #[default]
    Warn,
    /// Requests are sent and nothing is recorded.
    Allow,
}

/// Connection settings for one configured LLM provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderEndpointConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub protocol: Protocol,
    /// Which of OpenAI's APIs every model on an `openai` provider is
    /// spoken to in, where a person set it. Unset, each model is asked
    /// which it answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<OpenAiApi>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_secret_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// For a `plugin` provider, the adapter that speaks the
    /// endpoint's request shape, as `providers.<function>` or `<plugin>/<provider>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_dir: Option<PathBuf>,
    /// Whether an installed program may work on whatever it is set up with,
    /// such as a gateway or an API key, and not only on the person's plan.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub program_setup: bool,
    /// How long a held worker's session may sit idle on this route before a
    /// continued turn stops being the cheaper move. Routes differ — a proxy
    /// holding a prompt cache for minutes and a metered key holding none do
    /// not share a number — so this is declared per route and never defaulted
    /// to a global constant. `None` means this route makes no claim: a
    /// staleness reading over it reports the idle gap and says the verdict is
    /// unknown rather than guessing one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_staleness_threshold_ms: Option<u64>,
    /// What happens when a request would carry this provider's credential in
    /// plaintext to a remote address; `warn` unless the entry says otherwise.
    #[serde(default)]
    pub plaintext_credentials: PlaintextCredentialPolicy,
}

impl Default for ProviderEndpointConfig {
    fn default() -> Self {
        Self {
            display_name: None,
            protocol: Protocol::OpenAi,
            api: None,
            api_key_secret_ref: None,
            api_key_env: None,
            base_url: None,
            command: None,
            adapter: None,
            state_dir: None,
            program_setup: false,
            worker_staleness_threshold_ms: None,
            plaintext_credentials: PlaintextCredentialPolicy::Warn,
        }
    }
}

/// Configured LLM providers keyed by provider id.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ProviderCatalogConfig {
    pub default: String,
    #[serde(default)]
    pub entries: HashMap<String, ProviderEndpointConfig>,
}

impl ProviderCatalogConfig {
    pub fn default_provider(&self) -> Option<&ProviderEndpointConfig> {
        self.entries.get(&self.default)
    }
}

/// Model identity and metadata separate from provider connection settings.
///
/// As written in `config.toml` a row is what the owner decided about a
/// model; in a served catalogue it also carries what the model's listing
/// declares (see [`crate::model_listing`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelEndpointConfig {
    pub provider_id: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<swage_protocol::client::settings::Effort>,
    #[serde(default, skip_serializing_if = "ModelCapabilitiesConfig::is_empty")]
    pub capabilities: ModelCapabilitiesConfig,
    /// Whether the model is offered wherever a model is chosen. One the
    /// owner switched off keeps everything set on it.
    #[serde(
        default = "offered_by_default",
        skip_serializing_if = "offered_as_by_default"
    )]
    pub offered: bool,
    /// What the provider's model listing last declared about the model;
    /// each of the model's own settings overrides it. Taken from the saved
    /// listings when the catalogue is served, never written to the
    /// configuration.
    #[serde(skip)]
    pub listed: ListedCapabilities,
    /// What checks of the model on its provider found
    /// ([`crate::ModelListings::found_of`]); an answer neither the model's
    /// own settings nor its listing gives is taken from here before the
    /// protocol's. Taken from the saved findings when the catalogue is
    /// served, never written to the configuration.
    #[serde(skip)]
    pub checked: CheckedCapabilities,
    /// Which of OpenAI's APIs the model is spoken to in on an `openai`
    /// provider, and what decided it: a person's answer for the provider,
    /// else what asking the model found. `None` where nothing has, and the
    /// model is spoken to in Chat Completions. Settled when the catalogue
    /// is served ([`ProviderEndpointConfig::settled_api`]), never written
    /// to the configuration.
    #[serde(skip)]
    pub served_api: Option<Sourced<OpenAiApi>>,
    /// Whether the provider's listing, when last read, did not name the
    /// model.
    #[serde(skip)]
    pub missing_from_listing: bool,
    /// Whether the row is offered by its provider's listing alone, with
    /// nothing the owner set on it.
    #[serde(skip)]
    pub from_listing: bool,
}

fn offered_by_default() -> bool {
    true
}

// serde hands `skip_serializing_if` the field by reference.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn offered_as_by_default(offered: &bool) -> bool {
    *offered
}

impl Default for ModelEndpointConfig {
    fn default() -> Self {
        Self {
            provider_id: String::new(),
            model_id: String::new(),
            aliases: Vec::new(),
            context_window: None,
            generation_preset: None,
            default_effort: None,
            capabilities: ModelCapabilitiesConfig::default(),
            offered: true,
            listed: ListedCapabilities::default(),
            checked: CheckedCapabilities::default(),
            served_api: None,
            missing_from_listing: false,
            from_listing: false,
        }
    }
}

pub use swage_protocol::client::settings::{
    CapabilitySource, Checked, CheckedCapabilities, EffortParameters, InstructionLayout,
    ListedCapabilities, ModelAnswers, ModelCapabilitiesConfig, OpenAiApi, ReasoningReplay,
};

impl ModelEndpointConfig {
    /// What the model is called wherever one is chosen or named, in place
    /// of its catalogue key: the name its owner gave it, which is the first
    /// of the names it answers to, else the name its provider's listing
    /// gives it. A model with neither is called by its key.
    ///
    /// The name a person gives and an alias are one thing: whatever a model
    /// is shown as, it answers to ([`ModelCatalogConfig::lookup`]).
    pub fn shown_name(&self) -> Option<&str> {
        self.aliases
            .first()
            .map(String::as_str)
            .or(self.listed.name.as_deref())
    }

    /// The protocol a request for this model is made in on a provider of
    /// `protocol`: `protocol` itself, but on an `openai` provider the API
    /// settled for the model ([`Self::served_api`]). Every answer below
    /// about what `protocol` does for the model is about this one.
    pub fn served_over(&self, protocol: &Protocol) -> Protocol {
        match (protocol, self.served_api) {
            (
                Protocol::OpenAi,
                Some(Sourced {
                    value: OpenAiApi::Responses,
                    ..
                }),
            ) => Protocol::OpenAiResponses,
            _ => protocol.clone(),
        }
    }

    /// Which of OpenAI's APIs the model is spoken to in on a provider of
    /// `protocol`, and why; `None` where `protocol` speaks neither.
    pub fn api(&self, protocol: &Protocol) -> Option<ModelAnswer<OpenAiApi>> {
        let settled = match protocol {
            Protocol::OpenAi => self
                .served_api
                .unwrap_or(Sourced::protocol(OpenAiApi::ChatCompletions)),
            Protocol::OpenAiResponses => Sourced {
                value: OpenAiApi::Responses,
                source: CapabilitySource::Provider,
            },
            _ => return None,
        };
        let why = match settled.source {
            CapabilitySource::Provider => "The provider's settings say so.",
            CapabilitySource::Check => "Swage asked the model, and this API answered.",
            CapabilitySource::NotKnown => {
                "Not known: neither API answered when Swage asked. Until one does, Swage uses \
                 Chat Completions."
            }
            CapabilitySource::ProtocolDefault
            | CapabilitySource::Model
            | CapabilitySource::Listing => {
                "Not asked yet: Swage asks the model before it is first used."
            }
        };
        Some(ModelAnswer {
            answer: settled.value,
            source: settled.source,
            why: why.to_owned(),
        })
    }

    /// How far this model's earlier reasoning is sent back on this protocol:
    /// the model's own setting, else what its provider's listing declares,
    /// else the session's drawn default, else the protocol's default.
    pub fn reasoning_replay(
        &self,
        protocol: &Protocol,
        drawn: Option<ReasoningReplay>,
    ) -> ReasoningReplay {
        self.reasoning_replay_in_force(protocol, drawn).value
    }

    /// How far the model's earlier reasoning is sent back where the model
    /// or its listing decides it: the model's own setting, else what its
    /// provider's listing declares. `None` leaves it to the adapter.
    pub fn declared_reasoning_replay(&self) -> Option<ReasoningReplay> {
        self.capabilities
            .reasoning_replay
            .or(self.listed.reasoning_replay)
    }

    /// [`Self::reasoning_replay`] with where it comes from. A drawn default
    /// is reported as the protocol's, since neither the model nor its
    /// listing decided it.
    pub fn reasoning_replay_in_force(
        &self,
        protocol: &Protocol,
        drawn: Option<ReasoningReplay>,
    ) -> Sourced<ReasoningReplay> {
        let protocol = &self.served_over(protocol);
        if !protocol.supports_reasoning_replay() {
            return Sourced::protocol(ReasoningReplay::Off);
        }
        Sourced::first(
            self.capabilities.reasoning_replay,
            self.listed.reasoning_replay,
        )
        .unwrap_or_else(|| {
            Sourced::protocol(drawn.unwrap_or_else(|| protocol.default_reasoning_replay()))
        })
    }

    /// The model's context window: its own setting, else its listing's.
    pub fn context_window_in_force(&self) -> Option<Sourced<u32>> {
        Sourced::first(self.context_window, self.listed.context_window)
    }

    /// The most output tokens one response may carry: the model's own
    /// setting, else its listing's; `None` leaves it to the adapter.
    pub fn output_limit_in_force(&self) -> Option<Sourced<u32>> {
        Sourced::first(self.capabilities.output_limit, self.listed.output_limit)
    }

    /// The effort a turn on the model asks for on `protocol` when its
    /// caller and session name none: the model's own default, else its
    /// listing's. A listing whose effort control is a switch gives its
    /// default as on or off, not as a level, so that default stands only
    /// where the control served is that switch; where named levels serve
    /// the model instead, the listing named none of them, and a turn
    /// leaves the depth to the model.
    pub fn default_effort_in_force(
        &self,
        protocol: &Protocol,
    ) -> Option<Sourced<swage_core::Effort>> {
        Sourced::first(self.default_effort, self.listed_default_effort(protocol))
    }

    /// The default effort the model's listing gives that a turn on
    /// `protocol` takes where the model's own row names none
    /// ([`Self::default_effort_in_force`]).
    pub fn listed_default_effort(&self, protocol: &Protocol) -> Option<swage_core::Effort> {
        let served = self.served_effort(protocol);
        self.listed.default_effort.filter(|&level| {
            if self.listed.effort == Some(swage_core::EffortCapability::Switch) {
                served == swage_core::EffortCapability::Switch
            } else {
                // Keep the listed source when the protocol cannot carry
                // effort at all. Where named choices exist, an inherited
                // default must be one of those choices.
                let choices = served.choices();
                choices.levels.is_empty() || choices.serves(level)
            }
        })
    }

    /// What the model's effort control offers someone choosing its effort
    /// on `protocol`, with the default its listing gives, the default a
    /// turn is served, and whether a change costs the provider's cache
    /// ([`swage_core::EffortChoices`]).
    pub fn effort_choices(&self, protocol: &Protocol) -> swage_core::EffortChoices {
        let served = self.served_effort(protocol);
        swage_core::EffortChoices {
            listed_default: self.listed_default_effort(protocol),
            served_default: self
                .default_effort_in_force(protocol)
                .and_then(|default| swage_core::served_effort_level(default.value, &served)),
            change_costs_cache: self.effort_change_costs_cache(protocol).answer,
            ..served.choices()
        }
    }

    /// The effort control the model declares: its own setting, else its
    /// listing's. `None` leaves it to what the protocol documents, which is
    /// `documented`. A listing that says only that the model reasons
    /// ([`Self::listing_says_only_that_it_reasons`]) declares nothing over
    /// documented levels.
    pub fn declared_effort(
        &self,
        documented: Option<&swage_core::EffortCapability>,
    ) -> Option<swage_core::EffortCapability> {
        if let Some(documented) = documented
            && self.listing_says_only_that_it_reasons()
        {
            return Some(documented.clone());
        }
        self.capabilities
            .effort
            .clone()
            .or_else(|| self.listed.effort.clone())
    }

    /// Whether the effort control in force is a listing's switch that
    /// names no field to put it in: the word of a listing that says the
    /// model reasons and nothing of its levels. It is the model's control
    /// only where nothing documents levels for the model's id.
    fn listing_says_only_that_it_reasons(&self) -> bool {
        self.capabilities.effort.is_none()
            && self.listed.effort == Some(swage_core::EffortCapability::Switch)
            && self
                .capabilities
                .effort_parameters
                .as_ref()
                .or(self.listed.effort_parameters.as_ref())
                .is_none_or(|parameters| parameters.switch.is_none())
    }

    /// Where a request on `protocol` puts the model's effort level and
    /// switch: the model's own setting, else its listing's, and `None`
    /// over an adapter that cannot put them anywhere but its own field.
    pub fn effort_parameters(&self, protocol: &Protocol) -> Option<EffortParameters> {
        if !self.served_over(protocol).carries_effort_parameters() {
            return None;
        }
        self.capabilities
            .effort_parameters
            .clone()
            .or_else(|| self.listed.effort_parameters.clone())
    }

    /// Whether the row declares an effort switch and leaves the request
    /// field it goes in to its provider's listing, which on a provider that
    /// puts effort in fields a model names (Chat Completions) may name it.
    /// Until a listing does, the model is served no effort control.
    pub fn leaves_switch_field_to_listing(&self, protocol: &Protocol) -> bool {
        self.capabilities.effort == Some(swage_core::EffortCapability::Switch)
            && self.capabilities.effort_parameters.is_none()
            && protocol.carries_effort_parameters()
            && !protocol.carries_effort(&swage_core::EffortCapability::Switch, None)
    }

    /// The effort control the owner's own row gives the model on
    /// `protocol`, judged without anything its provider's listing
    /// declares: `None` where the row declares no control or leaves its
    /// switch's field to the listing ([`Self::leaves_switch_field_to_listing`]).
    pub fn owner_effort(&self, protocol: &Protocol) -> Option<swage_core::EffortCapability> {
        if self.leaves_switch_field_to_listing(protocol) {
            return None;
        }
        let declared = self.capabilities.effort.clone()?;
        // Validate the owner's declaration independently of the provider's
        // current budget floor. An existing default stays readable if that
        // floor leaves no usable level. New defaults are checked on save.
        Some(
            if protocol.carries_effort(&declared, self.capabilities.effort_parameters.as_ref()) {
                declared
            } else {
                swage_core::EffortCapability::None
            },
        )
    }

    /// The effort control a request on `protocol` carries for the model,
    /// weighing its declaration (own, else listed) against what the
    /// adapter puts in a request.
    pub fn served_effort(&self, protocol: &Protocol) -> swage_core::EffortCapability {
        let protocol = &self.served_over(protocol);
        let documented = protocol.documented_effort_capability(&self.model_id);
        protocol.served_effort_capability(
            &self.model_id,
            self.declared_effort(documented.as_ref()),
            self.effort_parameters(protocol).as_ref(),
        )
    }
}

impl From<swage_protocol::client::settings::ModelSettings> for ModelEndpointConfig {
    fn from(model: swage_protocol::client::settings::ModelSettings) -> Self {
        let swage_protocol::client::settings::ModelSettings {
            provider_id,
            model_id,
            aliases,
            context_window,
            generation_preset,
            default_effort,
            capabilities,
            offered,
            listed,
            checked,
            // The answers in force and found are worked out from the row,
            // never read back from a save; but which API serves the model
            // is told by them alone.
            answers,
            found: _,
            missing_from_listing,
            from_listing,
        } = model;
        Self {
            provider_id,
            model_id,
            aliases,
            context_window,
            generation_preset,
            default_effort,
            capabilities,
            offered,
            listed,
            checked,
            served_api: answers.and_then(|answers| answers.api).map(|api| Sourced {
                value: api.answer,
                source: api.source,
            }),
            missing_from_listing,
            from_listing,
        }
    }
}

impl From<ModelEndpointConfig> for swage_protocol::client::settings::ModelSettings {
    fn from(model: ModelEndpointConfig) -> Self {
        let ModelEndpointConfig {
            provider_id,
            model_id,
            aliases,
            context_window,
            generation_preset,
            default_effort,
            capabilities,
            offered,
            listed,
            checked,
            served_api: _,
            missing_from_listing,
            from_listing,
        } = model;
        Self {
            provider_id,
            model_id,
            aliases,
            context_window,
            generation_preset,
            default_effort,
            capabilities,
            offered,
            listed,
            checked,
            // A row alone does not say which protocol serves it:
            // `ModelEndpointConfig::answers` and `::found_answers` give
            // these to whoever knows.
            answers: None,
            found: None,
            missing_from_listing,
            from_listing,
        }
    }
}

/// A value a model is served with, and where it comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sourced<T> {
    pub value: T,
    pub source: CapabilitySource,
}

impl<T> Sourced<T> {
    /// The answer in force for something a check of the model can find,
    /// which is where the sources of every such answer are weighed: a
    /// person's `own` answer, else what the provider's listing states
    /// (`listed`), else what a check found (`checked`), else `protocol`,
    /// what Swage knows of the provider's protocol. A check that ran and
    /// could not tell does not let the protocol's answer pass as one
    /// Swage found: the value is still the protocol's, since a request has
    /// to be built on something, and its source is
    /// [`CapabilitySource::NotKnown`].
    pub fn settle(
        own: Option<T>,
        listed: Option<T>,
        checked: Option<Checked<T>>,
        protocol: T,
    ) -> Self {
        if let Some(stated) = Self::first(own, listed) {
            return stated;
        }
        match checked {
            Some(Checked {
                answer: Some(value),
                ..
            }) => Self {
                value,
                source: CapabilitySource::Check,
            },
            Some(Checked { answer: None, .. }) => Self {
                value: protocol,
                source: CapabilitySource::NotKnown,
            },
            None => Self::protocol(protocol),
        }
    }

    /// The model's own setting where it has one, else the listing's: the
    /// whole of what decides a value no check can find.
    pub fn first(own: Option<T>, listed: Option<T>) -> Option<Self> {
        match (own, listed) {
            (Some(value), _) => Some(Self {
                value,
                source: CapabilitySource::Model,
            }),
            (None, Some(value)) => Some(Self {
                value,
                source: CapabilitySource::Listing,
            }),
            (None, None) => None,
        }
    }

    pub fn protocol(value: T) -> Self {
        Self {
            value,
            source: CapabilitySource::ProtocolDefault,
        }
    }
}

impl ProviderEndpointConfig {
    /// The protocol the provider's own settings settle on for every model
    /// it serves: `protocol`, but for an `openai` provider a person set to
    /// the Responses API, that one.
    pub fn protocol_by_hand(&self) -> Protocol {
        match (&self.protocol, self.api) {
            (Protocol::OpenAi, Some(OpenAiApi::Responses)) => Protocol::OpenAiResponses,
            (protocol, _) => protocol.clone(),
        }
    }

    /// Whether a model row may set the same things on this provider as on
    /// `other`: their protocols by hand agree, and both or neither ask each
    /// model which API it answers, which leaves open what a set API rules
    /// out.
    pub fn serves_rows_as(&self, other: &Self) -> bool {
        self.protocol_by_hand() == other.protocol_by_hand()
            && self.asks_which_api() == other.asks_which_api()
    }

    /// Whether each model on the provider is asked which of OpenAI's APIs
    /// it answers.
    pub fn asks_which_api(&self) -> bool {
        self.protocol == Protocol::OpenAi && self.api.is_none()
    }

    /// Which API a model on this provider is spoken to in, given what
    /// asking it found: the provider's own setting, else the finding.
    /// `None` where neither says, and on a provider of another protocol.
    pub fn settled_api(&self, found: Option<Checked<OpenAiApi>>) -> Option<Sourced<OpenAiApi>> {
        if self.protocol != Protocol::OpenAi {
            return None;
        }
        if let Some(value) = self.api {
            return Some(Sourced {
                value,
                source: CapabilitySource::Provider,
            });
        }
        found.map(|found| Sourced {
            value: found.answer.unwrap_or(OpenAiApi::ChatCompletions),
            source: if found.answer.is_some() {
                CapabilitySource::Check
            } else {
                CapabilitySource::NotKnown
            },
        })
    }

    /// The base a turn's adapter joins its request paths to: the configured
    /// Base URL, else the protocol's own public endpoint. Empty for an
    /// installed program and for plugin providers, which have no default.
    pub fn request_base_url(&self) -> &str {
        self.base_url.as_deref().unwrap_or_else(|| {
            swage_protocol::client::settings::ProviderProtocol::from(&self.protocol)
                .default_base_url()
        })
    }
}

impl From<&Protocol> for swage_protocol::client::settings::ProviderProtocol {
    fn from(protocol: &Protocol) -> Self {
        match protocol {
            Protocol::OpenAi => Self::OpenAi,
            Protocol::OpenAiResponses => Self::OpenAiResponses,
            Protocol::Anthropic => Self::Anthropic,
            Protocol::Google => Self::Google,
            Protocol::OpenRouter => Self::OpenRouter,
            Protocol::Codex => Self::Codex,
            Protocol::Antigravity => Self::Antigravity,
            Protocol::ClaudeSubscription => Self::ClaudeSubscription,
            Protocol::Plugin => Self::Plugin,
        }
    }
}

impl Protocol {
    /// Whether turns run whole in a maker's own program installed on this
    /// machine, which holds its sign-in and talks to its service itself. Such
    /// a provider has no address, no key, and no single completion to offer:
    /// nothing but a turn can be asked of it.
    pub fn runs_installed_program(&self) -> bool {
        match self {
            Self::Codex | Self::Antigravity | Self::ClaudeSubscription => true,
            Self::OpenAi
            | Self::OpenAiResponses
            | Self::Anthropic
            | Self::Google
            | Self::OpenRouter
            | Self::Plugin => false,
        }
    }

    /// Whether this protocol's adapter can put an image on its provider's
    /// wire at all: the ceiling on what any model it serves may be set to
    /// read.
    pub fn carries_images(&self) -> bool {
        self.reads_images().0
    }

    /// Whether a model this protocol serves reads images when the model
    /// sets nothing, and what that rests on: every adapter that can carry
    /// an image assumes its model reads one, and a text-only model behind
    /// such an adapter says so in its own setting.
    pub fn reads_images(&self) -> (bool, &'static str) {
        match self {
            Self::OpenAi => (
                true,
                "the Chat Completions adapter carries images as image_url parts",
            ),
            Self::OpenAiResponses => (
                true,
                "the Responses adapter carries images as input_image parts",
            ),
            Self::Anthropic => (true, "the Messages adapter carries images as image blocks"),
            Self::Google => (true, "the Gemini adapter carries images as inline data"),
            Self::OpenRouter => (
                true,
                "the OpenRouter adapter carries images as image_url parts",
            ),
            Self::Codex => (false, "Swage's Codex integration sends text only"),
            Self::Antigravity | Self::ClaudeSubscription => {
                (true, "Swage sends the installed program inline images")
            }
            Self::Plugin => (
                false,
                "a plugin's adapter declares no way to carry an image",
            ),
        }
    }

    /// Whether Swage can send this protocol's earlier reasoning back.
    pub fn supports_reasoning_replay(&self) -> bool {
        match self {
            Self::OpenAi
            | Self::OpenAiResponses
            | Self::Anthropic
            | Self::Google
            | Self::OpenRouter => true,
            Self::Codex | Self::Antigravity | Self::ClaudeSubscription | Self::Plugin => false,
        }
    }

    /// Whether this protocol's adapter puts the effort control `capability`
    /// describes into a request. The Anthropic and OpenAI-family adapters
    /// send a named level, Gemini a thinking budget, and an installed program a
    /// named level with no off switch; a plugin's adapter is handed the resolved control
    /// whatever its shape. A capability the adapter would drop is one the
    /// product cannot honour.
    /// A switch-only control is carried by a Chat Completions adapter
    /// where `parameters` name the field that switches it, and on
    /// OpenRouter, whose endpoint takes `reasoning.enabled`, without one.
    pub fn carries_effort(
        &self,
        capability: &swage_core::EffortCapability,
        parameters: Option<&EffortParameters>,
    ) -> bool {
        use swage_core::EffortCapability;

        match (self, capability) {
            (_, EffortCapability::None) | (Self::Plugin, _) => true,
            // OpenRouter switches reasoning through its own
            // `reasoning.enabled` where the model names no field.
            (Self::OpenRouter, EffortCapability::Switch) => true,
            (Self::OpenAi, EffortCapability::Switch) => {
                parameters.is_some_and(|parameters| parameters.switch.is_some())
            }
            (
                Self::OpenAi | Self::OpenAiResponses | Self::Anthropic | Self::OpenRouter,
                EffortCapability::Levels { .. },
            ) => true,
            (
                Self::Anthropic | Self::OpenAi | Self::OpenAiResponses | Self::OpenRouter,
                EffortCapability::OffOnly,
            ) => true,
            (Self::Google, EffortCapability::Budget { .. } | EffortCapability::OffOnly) => true,
            (
                Self::Codex | Self::Antigravity | Self::ClaudeSubscription,
                EffortCapability::Levels { can_disable, .. },
            ) => !can_disable,
            _ => false,
        }
    }

    /// The adapters that send Chat Completions messages.
    pub fn uses_chat_completions(&self) -> bool {
        matches!(self, Self::OpenAi | Self::OpenRouter)
    }

    /// Whether this protocol's adapter can put an effort level and an
    /// on/off switch under fields a model names: the Chat Completions
    /// adapter, which also serves OpenRouter.
    pub fn carries_effort_parameters(&self) -> bool {
        self.uses_chat_completions()
    }

    /// Whether this protocol's adapter puts a reply-length preference in a
    /// request: only the Responses adapter does, as low verbosity.
    pub fn carries_short_replies(&self) -> bool {
        matches!(self, Self::OpenAiResponses)
    }

    /// Whether a model this protocol serves takes tools when neither its
    /// settings nor its provider's listing say, and what that rests on.
    pub fn supports_tools(&self) -> (bool, &'static str) {
        (
            true,
            "Swage offers tools to every model unless its settings or its provider's \
             listing say it takes none",
        )
    }

    pub fn default_reasoning_replay(&self) -> ReasoningReplay {
        if self.supports_reasoning_replay() {
            ReasoningReplay::EveryRequest
        } else {
            ReasoningReplay::Off
        }
    }
}

/// The model catalogue keyed by app-level model id: what is offered, the
/// owner's rows switched off, and the listings both draw on
/// ([`ModelCatalogConfig::serve`]).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelCatalogConfig {
    pub default: String,
    /// The model work marked light runs on, by catalogue key; empty where
    /// none is chosen. It names a model the way `default` does and is set
    /// at the same levels. Light work with none chosen, or with the one
    /// chosen not offered, runs where unmarked work would
    /// ([`ModelCatalogConfig::light_work_key`]).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub light: String,
    /// The models offered wherever a model is chosen.
    #[serde(default)]
    pub entries: HashMap<String, ModelEndpointConfig>,
    /// The owner's rows switched off: offered nowhere, kept with all that
    /// was set on them.
    #[serde(skip)]
    pub withheld: HashMap<String, ModelEndpointConfig>,
    /// What each provider's listing offered when last read.
    #[serde(skip)]
    pub listings: crate::model_listing::ModelListings,
}

impl ModelCatalogConfig {
    pub fn default_model(&self) -> Option<&ModelEndpointConfig> {
        self.entries.get(&self.default)
    }

    /// The catalogue key light work runs on: the Light work model where one
    /// is chosen and offered, else `otherwise`, the model the same work
    /// would run on unmarked. Light work is never refused for want of a
    /// Light work model.
    pub fn light_work_key<'a>(&'a self, otherwise: &'a str) -> &'a str {
        if !self.light.is_empty() && self.entries.contains_key(&self.light) {
            &self.light
        } else {
            otherwise
        }
    }

    /// Resolve an exact key or a unique alias. An error means the alias is shared.
    pub fn lookup(
        &self,
        name: &str,
    ) -> Result<Option<(&str, &ModelEndpointConfig)>, AmbiguousModelAlias> {
        if let Some((key, model)) = self.entries.get_key_value(name) {
            return Ok(Some((key, model)));
        }
        let mut aliases = self
            .entries
            .iter()
            .filter(|(_, model)| model.aliases.iter().any(|alias| alias == name));
        let first = aliases.next().map(|(key, model)| (key.as_str(), model));
        if aliases.next().is_some() {
            return Err(AmbiguousModelAlias);
        }
        Ok(first)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AmbiguousModelAlias;

/// The provider route a model draws on: the configured allowance and endpoint
/// its calls actually touch, named by its provider id.
///
/// A "route" means this and only this wherever the term is used — held-worker
/// staleness thresholds and per-route token accounting both resolve through
/// [`resolve_provider_route`], so the two never disagree about which
/// allowance a model belongs to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProviderRoute<'a> {
    /// The catalogue key selected by exact key or unique alias.
    pub model_key: &'a str,
    pub provider_id: &'a str,
    pub endpoint: &'a ProviderEndpointConfig,
    pub model: &'a ModelEndpointConfig,
}

/// Resolve the provider route a model id draws on.
///
/// `model` is matched against the catalogue's keys first and its declared
/// aliases second; `None` resolves the catalogue default. A model named but
/// absent from the catalogue has no route — the caller must say so rather
/// than substitute the default, since a mistyped model is not the default
/// model's allowance.
pub fn resolve_provider_route<'a>(
    models: &'a ModelCatalogConfig,
    providers: &'a ProviderCatalogConfig,
    model: Option<&str>,
) -> Option<ProviderRoute<'a>> {
    let (model_key, model) = match model {
        Some(name) => models.lookup(name).ok()??,
        None => {
            let (key, model) = models.entries.get_key_value(&models.default)?;
            (key.as_str(), model)
        }
    };
    let (provider_id, endpoint) = providers.entries.get_key_value(&model.provider_id)?;
    Some(ProviderRoute {
        model_key,
        provider_id,
        endpoint,
        model,
    })
}

use swage_protocol::plugin::isolate::{ModelAnswer, SessionModel};

impl ProviderRoute<'_> {
    /// The route's model as `swage.model()` answers it: its catalogue name,
    /// what is known of how it takes reasoning, and whether it reads images.
    pub fn session_model(&self) -> SessionModel {
        SessionModel {
            model: self.model_key.to_owned(),
            accepts_supplied_reasoning: self
                .model
                .accepts_supplied_reasoning(&self.endpoint.protocol)
                .into(),
            drops_earlier_reasoning: self
                .model
                .drops_earlier_reasoning(&self.endpoint.protocol)
                .into(),
            reads_images: self.model.reads_images(&self.endpoint.protocol),
            supports_tools: self.model.supports_tools(&self.endpoint.protocol),
        }
    }
}

impl ModelEndpointConfig {
    /// Whether this model takes reasoning a plugin's step supplies on an
    /// assistant message when `protocol` serves it: the model's own
    /// setting, else no where its provider's listing says it does not
    /// reason, else the protocol's default.
    pub fn accepts_supplied_reasoning(&self, protocol: &Protocol) -> SettledAnswer {
        // A listing that says the model does not reason says it takes no
        // reasoning; one that says it reasons leaves the protocol to answer.
        settled(
            self.capabilities.accepts_supplied_reasoning,
            self.listed.reasons.filter(|reasons| !reasons),
            self.checked.accepts_supplied_reasoning,
            self.served_over(protocol).accepts_supplied_reasoning(),
        )
    }

    /// Whether this model's provider drops reasoning from replies before
    /// the latest user message when `protocol` serves it: the model's own
    /// setting, else what a check of the model found, else the protocol's
    /// default. No listing states it.
    pub fn drops_earlier_reasoning(&self, protocol: &Protocol) -> SettledAnswer {
        settled(
            self.capabilities.drops_earlier_reasoning,
            None,
            self.checked.drops_earlier_reasoning,
            self.served_over(protocol).drops_earlier_reasoning(),
        )
    }

    /// The control a request carries and the source that decided it. A
    /// listing that only mentions reasoning yields to documented levels.
    pub fn effort_answer(
        &self,
        protocol: &Protocol,
    ) -> Option<ModelAnswer<swage_core::EffortCapability>> {
        let route = self.served_over(protocol);
        let documented = route.documented_effort_capability(&self.model_id);
        let (source, why) = if self.capabilities.effort.is_some() {
            (CapabilitySource::Model, "You set the effort control.")
        } else if self.listed.effort.is_some()
            && !(documented.is_some() && self.listing_says_only_that_it_reasons())
        {
            (
                CapabilitySource::Listing,
                "The provider lists the effort control.",
            )
        } else {
            documented?;
            (
                CapabilitySource::ProtocolDefault,
                "The provider documents the effort control for this model.",
            )
        };
        let answer = self.served_effort(protocol);
        Some(ModelAnswer {
            answer,
            source,
            why: why.into(),
        })
    }

    /// Capability only. It does not change how many calls a turn permits.
    pub fn several_tool_calls(&self) -> Option<ModelAnswer> {
        let own = self.capabilities.several_tool_calls;
        let listed = self.listed.several_tool_calls;
        let checked = self.checked.several_tool_calls;
        (own.is_some() || listed.is_some() || checked.is_some()).then(|| {
            settled(
                own,
                listed,
                checked,
                (false, "Swage requests one call at a time"),
            )
            .into()
        })
    }

    /// What the model does when `protocol` serves it, each answer as it
    /// stands with its source: what the Settings page states on the
    /// model's row.
    pub fn answers(&self, protocol: &Protocol) -> ModelAnswers {
        ModelAnswers {
            api: self.api(protocol),
            accepts_supplied_reasoning: self.accepts_supplied_reasoning(protocol).into(),
            drops_earlier_reasoning: self.drops_earlier_reasoning(protocol).into(),
            reads_images: self.reads_images(protocol),
            supports_tools: self.supports_tools(protocol),
            several_tool_calls: self.several_tool_calls(),
            effort: self.effort_answer(protocol),
            effort_change_costs_cache: self.effort_change_costs_cache(protocol).into(),
        }
    }

    /// [`Self::answers`] with nothing of a person's own set on the model:
    /// what Swage found, which is what clearing a person's answer returns
    /// the model to.
    pub fn found_answers(&self, protocol: &Protocol) -> ModelAnswers {
        Self {
            capabilities: ModelCapabilitiesConfig::default(),
            ..self.clone()
        }
        .answers(protocol)
    }

    /// Whether a change of this model's effort loses its provider's prompt
    /// cache when `protocol` serves it: the model's own setting, else what
    /// its provider's listing declares, else the protocol's default.
    pub fn effort_change_costs_cache(&self, protocol: &Protocol) -> SettledAnswer {
        settled(
            self.capabilities.effort_change_costs_cache,
            self.listed.effort_change_costs_cache,
            None,
            protocol.effort_change_costs_cache(&self.model_id),
        )
    }

    /// Whether this model reads images when `protocol` serves it: the
    /// model's own setting, else what its provider's listing declares,
    /// else the protocol's default. Over an adapter that cannot carry
    /// images the answer is no, whatever the setting or listing says.
    pub fn reads_images(&self, protocol: &Protocol) -> ModelAnswer {
        let protocol = &self.served_over(protocol);
        let default = protocol.reads_images();
        if !protocol.carries_images() {
            return ModelAnswer {
                answer: false,
                source: CapabilitySource::ProtocolDefault,
                why: format!(
                    "Its provider's protocol cannot carry images: {}.",
                    default.1
                ),
            };
        }
        settled(
            self.capabilities.reads_images,
            self.listed.reads_images,
            self.checked.reads_images,
            default,
        )
        .into()
    }

    /// Whether this model takes tools when `protocol` serves it: the
    /// model's own setting, else what its provider's listing declares,
    /// else the protocol's default.
    pub fn supports_tools(&self, protocol: &Protocol) -> ModelAnswer {
        settled(
            self.capabilities.supports_tools,
            self.listed.supports_tools,
            self.checked.supports_tools,
            self.served_over(protocol).supports_tools(),
        )
        .into()
    }

    /// Whether requests ask this model for short replies when `provider`
    /// serves it: the model's own setting, or, where it sets none, what is
    /// known of the model on that provider's endpoint.
    pub fn asks_for_short_replies(&self, provider: &ProviderEndpointConfig) -> SettledAnswer {
        settled(
            self.capabilities.short_replies,
            None,
            None,
            short_replies_default(
                &self.served_over(&provider.protocol),
                provider.request_base_url(),
                &self.model_id,
            ),
        )
    }
}

/// Whether `model_id` on `provider` is asked for short replies when its
/// settings say nothing, and what that rests on. Only OpenAI's own
/// Responses endpoint is known to take the preference, and there every GPT
/// model from GPT-5 on takes it except the chat-tuned ones.
fn short_replies_default(
    protocol: &Protocol,
    base_url: &str,
    model_id: &str,
) -> (bool, &'static str) {
    if !protocol.carries_short_replies() {
        return (
            false,
            "only the OpenAI Responses API is known to take a reply-length preference",
        );
    }
    if !is_openais_own(base_url) {
        return (
            false,
            "an endpoint other than OpenAI's own may refuse the Responses API's \
             reply-length preference",
        );
    }
    let model = model_id.trim().to_ascii_lowercase();
    if gpt_generation(&model).is_some_and(|generation| generation >= 5) && !model.contains("-chat")
    {
        (
            true,
            "OpenAI's GPT models from GPT-5 on take a low-verbosity preference on its own \
             endpoint",
        )
    } else {
        (
            false,
            "OpenAI's chat-tuned models and those before GPT-5 refuse a verbosity other than \
             medium",
        )
    }
}

/// Whether `base_url` is OpenAI's own endpoint, rather than one compatible
/// with it.
pub fn is_openais_own(base_url: &str) -> bool {
    endpoint_host(base_url) == Some("api.openai.com")
}

/// The host `base_url` names, without scheme, credentials or port.
fn endpoint_host(base_url: &str) -> Option<&str> {
    let (_, rest) = base_url.trim().split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    host.split(':').next().filter(|host| !host.is_empty())
}

/// The generation a `gpt-<n>…` model id names (`5` for `gpt-5.6-luna`).
fn gpt_generation(model: &str) -> Option<u32> {
    let rest = model.strip_prefix("gpt-")?;
    let digits = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..digits].parse().ok()
}

/// One of the answers a model gives about how it is served, and what
/// decides it ([`Sourced::settle`]): the model's own setting, what its
/// provider's listing declares, what a check of the model found, or the
/// default where none says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettledAnswer {
    /// The answer Swage acts on. Where `source` is
    /// [`CapabilitySource::NotKnown`] it is the protocol's default, held
    /// as what Swage does meanwhile and not as something it found.
    pub answer: bool,
    pub source: CapabilitySource,
    /// What the default rests on, kept whichever decides.
    grounds: &'static str,
}

impl SettledAnswer {
    /// Why the answer is what it is, in words a plugin's author or a
    /// person reading the model's row reads.
    pub fn why(&self) -> String {
        match self.source {
            CapabilitySource::Model => "This model's settings say so.".to_owned(),
            CapabilitySource::Provider => "Its provider's settings say so.".to_owned(),
            CapabilitySource::Listing => "Its provider's model listing says so.".to_owned(),
            CapabilitySource::Check => "A check of the model on its provider found so.".to_owned(),
            CapabilitySource::ProtocolDefault => {
                format!("The default for its provider's protocol: {}.", self.grounds)
            }
            CapabilitySource::NotKnown => format!(
                "Not known: a check of the model on its provider could not tell. Until one \
                 can, Swage goes by the default for its provider's protocol: {}.",
                self.grounds
            ),
        }
    }
}

impl From<SettledAnswer> for ModelAnswer {
    fn from(settled: SettledAnswer) -> Self {
        Self {
            answer: settled.answer,
            source: settled.source,
            why: settled.why(),
        }
    }
}

/// Whether `model` names a Claude model as an endpoint relaying Anthropic's
/// models spells it: `claude-…` itself; behind a path, as OpenRouter's
/// `anthropic/claude-…`, Vertex AI's `publishers/anthropic/models/claude-…`
/// or a Bedrock ARN ending in a model or profile id; or behind Bedrock's
/// vendor prefix, alone (`anthropic.claude-…`) or after an inference
/// profile's region (`us.anthropic.claude-…`, `global.anthropic.claude-…`).
pub fn names_a_claude_model(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    let name = model.rsplit('/').next().unwrap_or_default();
    let name = name
        .split_once("anthropic.")
        .map_or(name, |(_, after)| after);
    name.starts_with("claude-") || name == "claude"
}

/// A yes-or-no answer settled from its sources by [`Sourced::settle`], with
/// what the protocol's default rests on. An answer no listing states, or no
/// check can find, passes `None` for that source.
fn settled(
    setting: Option<bool>,
    listed: Option<bool>,
    checked: Option<Checked<bool>>,
    (default, grounds): (bool, &'static str),
) -> SettledAnswer {
    let Sourced { value, source } = Sourced::settle(setting, listed, checked, default);
    SettledAnswer {
        answer: value,
        source,
        grounds,
    }
}

impl Protocol {
    /// Whether a model this protocol serves takes supplied reasoning when
    /// the model sets nothing, and what that rests on: only Chat Completions
    /// takes reasoning written elsewhere, in the `reasoning_content` field
    /// open reasoning models' servers read.
    pub fn accepts_supplied_reasoning(&self) -> (bool, &'static str) {
        match self {
            Self::OpenAi => (
                true,
                "Chat Completions servers for reasoning models read an assistant \
                 message's reasoning_content",
            ),
            Self::Anthropic => (
                false,
                "the Messages API takes a thinking block only with the signature of the \
                 model that wrote it",
            ),
            Self::OpenAiResponses => (
                false,
                "the Responses API takes a reasoning item only as the encrypted content \
                 its model returned",
            ),
            Self::Google => (
                false,
                "the Gemini API takes reasoning back only as the thought signatures its \
                 model returned",
            ),
            Self::OpenRouter => (
                false,
                "OpenRouter passes reasoning on only in the form the routed model \
                 returned it",
            ),
            Self::Codex => (
                false,
                "the Codex runtime keeps its own thread, which Swage does not write into",
            ),
            Self::Antigravity | Self::ClaudeSubscription => (
                false,
                "the installed program keeps its own conversation, which Swage does not \
                 write into",
            ),
            Self::Plugin => (
                false,
                "a plugin's adapter builds the request, and is not known to carry \
                 supplied reasoning",
            ),
        }
    }

    /// Whether a request on this protocol for `model` at another effort
    /// than the one before it loses the provider's prompt cache when the
    /// model's row sets nothing, and what that rests on. A Claude model
    /// loses it wherever it is served, since the cache it reads is
    /// Anthropic's whichever endpoint relays the request; where Swage knows
    /// of no such loss, it answers that the cache is kept.
    pub fn effort_change_costs_cache(&self, model: &str) -> (bool, &'static str) {
        const CLAUDE: &str = "Anthropic's prompt cache, which a Claude model reads wherever it \
                              is served, keeps no message across a change to a request's \
                              thinking settings";
        if *self == Self::Anthropic || names_a_claude_model(model) {
            return (true, CLAUDE);
        }
        (
            false,
            "Swage knows of nothing that ties this provider's prompt cache to the effort \
             asked for",
        )
    }

    /// Whether a provider this protocol speaks to drops reasoning from
    /// replies before the latest user message when the model sets nothing,
    /// and what that rests on. Where Swage cannot tell, it answers that the
    /// reasoning is dropped.
    pub fn drops_earlier_reasoning(&self) -> (bool, &'static str) {
        match self {
            Self::Anthropic => (
                false,
                "Claude models from Opus 4.5 on keep thinking from earlier turns in \
                 context",
            ),
            Self::OpenAiResponses => (
                true,
                "OpenAI's reasoning models drop reasoning items from before the latest \
                 user message",
            ),
            Self::OpenAi => (
                true,
                "the chat templates of open reasoning models drop reasoning from before \
                 the latest user message",
            ),
            Self::Google => (
                true,
                "Gemini models do not carry their thoughts from earlier turns into \
                 later ones",
            ),
            Self::OpenRouter => (
                true,
                "most routed reasoning models drop reasoning from before the latest \
                 user message",
            ),
            Self::Codex | Self::Antigravity | Self::ClaudeSubscription | Self::Plugin => (
                true,
                "Swage cannot tell what this provider keeps, so it takes the reasoning \
                 as dropped",
            ),
        }
    }
}

/// Sandbox isolation settings.
pub use swage_protocol::client::settings::{SandboxConfig, SandboxNetwork};

/// Log verbosity levels.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Trace,
    Debug,
    #[default]
    Info,
    Warn,
    Error,
}

/// Logging settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoggingConfig {
    pub level: LogLevel,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: LogLevel::Info,
        }
    }
}

/// Tool settings and permission rules, declared with the runtime settings.
pub use swage_protocol::client::settings::{
    BrowserScreenshotPolicy, BrowserToolConfig, PythonExecuteToolConfig, PythonRuntimePolicy,
    RequireApprovalEntry, RequireApprovalOptions, SearchProviderConfig, ToolConfig,
    ToolPermissionConfig,
};

/// Context assembly settings — controls how the agent's context window is built
/// before each inference call.
pub use swage_protocol::client::settings::ContextConfig;

/// Per-model token pricing in microcents per million tokens.
///
/// Prices are stored as integers to avoid floating-point rounding when
/// computing costs across large token counts.
pub use swage_protocol::client::settings::ModelPricing;

/// Model pricing configuration — optional per-model cost data for observability.
///
/// When a model is absent from the map, `compute_cost` returns `None`
/// rather than zero so callers can distinguish "free/unknown" from "configured zero".
pub use swage_protocol::client::settings::PricingConfig;

/// Observability settings for the gateway.
///
/// When `force_on` is true, all WebSocket connections are treated as
/// subscribed to every observability channel — no explicit subscribe
/// message is required from the client. Useful for development and
/// single-user deployments.
pub use swage_protocol::client::settings::ObservabilityConfig;

/// Experiment switches for hidden runtime variants.
///
/// Variant ids are an operator/runtime concern. User-facing and model-facing
/// surfaces should continue to name the function being performed, while this
/// section decides whether the runtime may choose among alternative
/// implementations behind that stable surface.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentationConfig {
    /// Master switch for every experimental variant decision.
    ///
    /// Binds the selections made after it is read: when false, a location
    /// reaching its selection point serves its default implementation and
    /// records only that experimentation was disabled. A session or task
    /// that has already recorded a variant keeps serving it for its whole
    /// life — one draw serves that session or task — so turning the switch
    /// off changes nothing already drawn.
    #[serde(default = "default_experimentation_enabled")]
    pub enabled: bool,
    /// Per-location controls keyed by stable runtime location id.
    ///
    /// Location ids are intentionally application-defined strings so callers
    /// can address broad areas such as `context.assembly` or precise work such
    /// as `task.important-import`. Entries merge across config layers by key.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub locations: HashMap<String, ExperimentLocationConfig>,
}

fn default_experimentation_enabled() -> bool {
    true
}

impl Default for ExperimentationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            locations: HashMap::new(),
        }
    }
}

impl ExperimentationConfig {
    pub fn is_enabled_for(&self, location_id: &str) -> bool {
        self.enabled
            && self
                .locations
                .get(location_id)
                .is_none_or(|location| location.enabled)
    }

    pub fn forced_variant_for(&self, location_id: &str) -> Option<&str> {
        self.locations
            .get(location_id)
            .filter(|location| self.enabled && location.enabled)
            .and_then(|location| location.forced_variant.as_deref())
    }
}

/// Per-location experiment controls.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentLocationConfig {
    /// Whether this exact location may participate in experimentation.
    #[serde(default = "default_experimentation_enabled")]
    pub enabled: bool,
    /// Optional operator pin for deterministic dogfooding.
    ///
    /// This is useful for forcing a specific variant during a session or task
    /// without changing the public function name that the user and model see.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forced_variant: Option<String>,
}

impl Default for ExperimentLocationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            forced_variant: None,
        }
    }
}

/// Output schema validation settings — controls structured-output enforcement
/// for the agent's final response.
///
/// When `schema` is `Some`, the agent's response is validated against the
/// provided JSON Schema. On failure, the agent retries up to `max_retries`
/// times before giving up and surfacing an error event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputConfig {
    /// JSON Schema the agent response must conform to. `None` disables
    /// schema validation entirely.
    pub schema: Option<serde_json::Value>,
    /// Maximum number of validation-retry attempts before the turn is
    /// considered failed. Defaults to 3.
    pub max_retries: u32,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            schema: None,
            max_retries: 3,
        }
    }
}

/// How long a question to the person waits for an answer, declared with the
/// runtime settings.
pub use swage_protocol::client::settings::{HitlConfig, QuestionTimerConfig};

/// The timers that apply to each kind of question, read from [`HitlConfig`].
pub trait QuestionTimers {
    /// The timer a question of `kind` runs under, or `None` where it waits
    /// until answered.
    fn timer_for(&self, kind: QuestionKind) -> Option<QuestionTimer>;
    /// What a timer that runs out does to the turn, for a question of
    /// `kind`: its kind's policy, or else the one for every kind. A timer
    /// its asker sets without a policy (a tool's `require_approval` entry,
    /// a hook's request) takes this one.
    fn policy_for(&self, kind: QuestionKind) -> ApprovalTimeoutPolicy;
}

impl QuestionTimers for HitlConfig {
    fn timer_for(&self, kind: QuestionKind) -> Option<QuestionTimer> {
        let seconds = timer_for_kind(self, kind)
            .and_then(|timer| timer.timeout)
            .or(self.timeout)?;
        Some(QuestionTimer {
            after: std::time::Duration::from_secs(seconds),
            policy: self.policy_for(kind),
        })
    }

    fn policy_for(&self, kind: QuestionKind) -> ApprovalTimeoutPolicy {
        timer_for_kind(self, kind)
            .and_then(|timer| timer.timeout_policy.clone())
            .unwrap_or_else(|| self.timeout_policy.clone())
    }
}

fn timer_for_kind(hitl: &HitlConfig, kind: QuestionKind) -> Option<&QuestionTimerConfig> {
    match kind {
        QuestionKind::ToolCall => hitl.tool_call.as_ref(),
        QuestionKind::Location => hitl.location.as_ref(),
        QuestionKind::Site => hitl.site.as_ref(),
        QuestionKind::Unsandboxed => hitl.unsandboxed.as_ref(),
        QuestionKind::Unrestricted => hitl.unrestricted.as_ref(),
        // How long a change waits to be kept is set by whoever made it.
        QuestionKind::KeepChange => None,
    }
}

/// Inter-agent communication settings, declared with the runtime settings.
pub use swage_protocol::client::settings::{
    CommunicationConfig, ContextTransferConfig, ContextTransferField, ContextTransferMode,
    ContextTransferTargetConfig,
};

/// Scheduler settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SchedulingConfig {
    /// Maximum age for terminal schedule-run rows before retention may reap
    /// them (days). Audit events remain the durable reconstruction record.
    /// Default: 90 days.
    #[serde(default = "default_run_history_max_age_days")]
    pub run_history_max_age_days: u64,
    /// Maximum terminal schedule-run rows kept per schedule. Active rows are
    /// never counted against or removed by this cap.
    /// Default: 500 rows.
    #[serde(default = "default_run_history_max_per_schedule")]
    pub run_history_max_per_schedule: u32,
}

fn default_run_history_max_age_days() -> u64 {
    90
}

fn default_run_history_max_per_schedule() -> u32 {
    500
}

impl Default for SchedulingConfig {
    fn default() -> Self {
        Self {
            run_history_max_age_days: default_run_history_max_age_days(),
            run_history_max_per_schedule: default_run_history_max_per_schedule(),
        }
    }
}

// Declared once in swage-protocol: the wire type and the resolved config
// type are one definition, with the partial, schema and semantics beside it.
pub use swage_protocol::client::access::AccessGateMode;
pub use swage_protocol::client::settings::{
    AttachmentsConfig, MemoryConfig, SessionsConfig, VoiceConfig,
};

/// Named generation parameters that can be applied to provider requests.
///
/// A preset may hold no parameter: a model bound to it uses the provider's
/// defaults. Settings refuses to empty a preset by editing it, but one the
/// configuration already holds empty loads and saves back as it is.
pub use swage_protocol::client::settings::GenerationPresetConfig;

/// Global generation preset catalogue. `None` is intentionally not represented
/// here; it is a built-in UI/runtime selection meaning provider defaults.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct GenerationConfig {
    #[serde(default)]
    pub presets: HashMap<String, GenerationPresetConfig>,
}

/// Configured external communication channels.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ChannelsConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telegram: Option<TelegramChannelConfig>,
}

/// Telegram bot API polling settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelegramChannelConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_token_secret_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_token_env: Option<String>,
    #[serde(default = "default_telegram_api_base_url")]
    pub api_base_url: String,
    #[serde(default = "default_telegram_poll_timeout_secs")]
    pub poll_timeout_secs: u64,
}

impl Default for TelegramChannelConfig {
    fn default() -> Self {
        Self {
            bot_token_secret_ref: None,
            bot_token_env: None,
            api_base_url: default_telegram_api_base_url(),
            poll_timeout_secs: default_telegram_poll_timeout_secs(),
        }
    }
}

fn default_telegram_api_base_url() -> String {
    "https://api.telegram.org".to_string()
}

fn default_telegram_poll_timeout_secs() -> u64 {
    25
}

/// The tool lists a topic's or an agent's configuration file sets, each of
/// which stands in place of the installation's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScopedToolLists {
    pub allow: bool,
    pub deny: bool,
}

/// What waits for the person's yes. A configuration that says nothing of it
/// has the shipped list, never an empty one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WaitsForYesList(pub Vec<swage_protocol::client::resource::WaitsForYes>);

impl Default for WaitsForYesList {
    fn default() -> Self {
        Self(swage_protocol::client::resource::WaitsForYes::shipped())
    }
}

impl std::ops::Deref for WaitsForYesList {
    type Target = [swage_protocol::client::resource::WaitsForYes];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Fully resolved configuration — the merged output of all hierarchy levels.
///
/// This is what consumers receive after discovery, loading, validation, and
/// cascade merging have all completed.
// ResolvedConfig derives Default — all section types implement Default,
// and String::default() produces the empty string for instructions.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ResolvedConfig {
    pub server: ServerConfig,
    /// Canonical provider catalogue. Prefer this over the legacy singular
    /// `provider` field when selecting runtime backends.
    pub providers: ProviderCatalogConfig,
    /// Canonical model catalogue. Model entries point at provider catalogue ids.
    pub models: ModelCatalogConfig,
    pub sandbox: SandboxConfig,
    pub logging: LoggingConfig,
    /// Experimentation settings — controls hidden runtime variants.
    pub experimentation: ExperimentationConfig,
    /// Output schema validation settings — JSON Schema and retry limits.
    /// Defaults to no schema (validation disabled) with 3 retries.
    pub output: OutputConfig,
    /// Skills declared by the resolved durable agent definition.
    ///
    /// This runtime-only overlay is empty for file configuration and is
    /// populated after durable-definition resolution.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub declared_skills: Vec<String>,
    /// The tools the resolved durable agent definition names that this
    /// configuration does not give the agent, each with why. Runtime-only,
    /// as `declared_skills` is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools_without_effect: Vec<swage_protocol::client::context::ToolWithoutEffect>,
    /// Each deny entry with its own bundle members, before the dispatcher
    /// joins lists and expands bundles. A tool can join the registry later.
    #[serde(skip)]
    pub original_denials: Vec<(String, Vec<String>)>,
    /// The names on each side of a narrowed grant that can give a tool
    /// indirectly, or name that tool itself. A later denial can remove
    /// the last source on one side. Runtime only, like original_denials.
    #[serde(skip)]
    pub tool_grant_bounds: Vec<Vec<String>>,
    /// Which of the tool lists this configuration carries come from a topic's
    /// or an agent's file and not from the installation. Runtime-only, set as
    /// the layers are merged.
    #[serde(skip)]
    pub scoped_tool_lists: ScopedToolLists,
    /// The tool bundles this configuration defines, kept once narrowing its
    /// grants has put tools in their place: the deny rules of a definition
    /// applied later still name them. Runtime-only.
    #[serde(skip)]
    pub narrowed_tool_bundles: Option<std::collections::BTreeMap<String, Vec<String>>>,
    /// Scheduler settings, including local run-history retention.
    pub scheduling: SchedulingConfig,
    /// The declared runtime sections, such as `[voice]` and
    /// `[sessions]`, collected in `swage_protocol::client::runtime_settings`.
    #[serde(flatten)]
    pub runtime: swage_protocol::client::runtime_settings::RuntimeSettings,
    /// Named generation parameter presets available to model entries.
    pub generation: GenerationConfig,
    /// External communication channel configuration.
    pub channels: ChannelsConfig,
    /// Assembled instruction text from all hierarchy levels, in order.
    pub instructions: String,
    /// Source level of each instruction file or definition overlay.
    /// Runtime metadata retained with the text, never reconstructed from it.
    #[serde(skip)]
    pub instruction_sources: Vec<HierarchyLevel>,
    /// Skip approval prompts for granted tools and out-of-workspace requests.
    /// Tool grants and explicit denies still govern every call.
    #[serde(default)]
    pub dangerously_skip_permissions: bool,
    /// The selectable agent new conversations start with in this scope.
    #[serde(default)]
    pub default_agent: Option<String>,
    /// The preset a new session in this scope starts under. A topic's
    /// setting overlays the install's; a session keeps the preset it
    /// started with, or the one the person switched it to, and a turn's
    /// configuration carries its session's preset here.
    #[serde(default)]
    pub permission_preset: swage_protocol::client::permission::PermissionPreset,
    /// What waits for the person's yes in this scope. A topic's list takes
    /// the place of the install's. Changing how freely agents run or this
    /// list itself also waits, except under No limits.
    #[serde(default)]
    pub waits_for_yes: WaitsForYesList,
    /// Whether what an agent would change waits for the person's yes,
    /// chosen, kept and carried with `permission_preset`.
    #[serde(default)]
    pub ask_before_changes: bool,
    /// The service addresses an agent set. Never read from or written to a
    /// configuration file: the global load takes it from the record kept
    /// beside `config.toml` ([`crate::agent_set_endpoints`]), and a scope's
    /// overlay keeps the running configuration's.
    #[serde(default, skip_serializing_if = "crate::AgentSetEndpoints::is_empty")]
    pub agent_set_endpoints: crate::AgentSetEndpoints,
    /// Which change made this the running configuration: each one that
    /// replaces it counts one more than the configuration it replaces, from
    /// zero as the process loads it. It is held with the settings it numbers
    /// so that a reader takes both at once. Only the running configuration
    /// has one; a scope's overlay is resolved for a turn and reads as zero.
    #[serde(skip)]
    pub revision: u64,
}

impl ResolvedConfig {
    /// How a new session in this scope runs, or the session whose turn this
    /// configuration is for.
    pub fn permission_choice(&self) -> swage_protocol::client::permission::PermissionChoice {
        swage_protocol::client::permission::PermissionChoice {
            preset: self.permission_preset,
            ask_before_changes: self.ask_before_changes,
        }
    }

    pub fn set_permission_choice(
        &mut self,
        choice: swage_protocol::client::permission::PermissionChoice,
    ) {
        self.permission_preset = choice.preset;
        self.ask_before_changes = choice.ask_before_changes;
    }

    /// The tool bundles a rule written for this configuration can name,
    /// whatever has narrowed its grants since.
    #[must_use]
    pub fn tool_bundles(&self) -> &std::collections::BTreeMap<String, Vec<String>> {
        self.narrowed_tool_bundles
            .as_ref()
            .unwrap_or(&self.runtime.tools.permissions.bundles)
    }

    /// The catalogue model a session under this configuration is served by,
    /// as `swage.model()` answers it; `None` where it names no configured
    /// model and provider.
    pub fn session_model(&self) -> Option<SessionModel> {
        resolve_provider_route(&self.models, &self.providers, None)
            .map(|route| route.session_model())
    }

    pub fn default_model_id(&self) -> &str {
        self.models
            .default_model()
            .map(|model| model.model_id.as_str())
            .unwrap_or("")
    }

    /// The effort a turn on catalogue `model` asks for when its caller and
    /// session name none ([`ModelEndpointConfig::default_effort_in_force`]),
    /// on the protocol of the provider that serves it; where that provider
    /// is not configured, only the model's own default.
    pub fn model_default_effort(
        &self,
        model: &ModelEndpointConfig,
    ) -> Option<Sourced<swage_core::Effort>> {
        match self.providers.entries.get(&model.provider_id) {
            Some(provider) => model.default_effort_in_force(&provider.protocol),
            None => Sourced::first(model.default_effort, None),
        }
    }

    pub fn default_provider_endpoint(&self) -> Option<&ProviderEndpointConfig> {
        let model = self.models.default_model()?;
        self.providers.entries.get(&model.provider_id)
    }

    /// The protocol the default model is served over on its provider.
    pub fn default_provider_protocol(&self) -> Protocol {
        self.default_provider_endpoint()
            .zip(self.models.default_model())
            .map(|(provider, model)| model.served_over(&provider.protocol))
            .unwrap_or(Protocol::OpenAi)
    }

    pub fn set_default_model_id(&mut self, model_id: String) {
        if self.models.default.is_empty() {
            self.models.default = "default".to_string();
        }
        let model = self
            .models
            .entries
            .entry(self.models.default.clone())
            .or_insert_with(|| ModelEndpointConfig {
                provider_id: String::new(),
                model_id: String::new(),
                aliases: Vec::new(),
                context_window: None,
                generation_preset: None,
                default_effort: None,
                capabilities: ModelCapabilitiesConfig::default(),
                listed: Default::default(),
                checked: CheckedCapabilities::default(),
                served_api: None,
                missing_from_listing: false,
                offered: true,
                from_listing: false,
            });
        model.model_id = model_id;
    }
}

pub use swage_protocol::client::settings_section::HierarchyLevel;

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_and_requests_use_the_same_provider_addresses() {
        for protocol in [
            Protocol::OpenAi,
            Protocol::OpenAiResponses,
            Protocol::Anthropic,
            Protocol::Google,
            Protocol::OpenRouter,
            Protocol::Plugin,
            Protocol::Antigravity,
            Protocol::ClaudeSubscription,
            Protocol::Codex,
        ] {
            let shown: swage_protocol::client::settings::ProviderProtocol =
                serde_json::from_value(serde_json::to_value(&protocol).unwrap()).unwrap();
            let mut provider = ProviderEndpointConfig {
                protocol,
                base_url: None,
                ..ProviderEndpointConfig::default()
            };
            assert_eq!(provider.request_base_url(), shown.default_base_url());
            provider.base_url = Some("https://proxy.example".into());
            assert_eq!(provider.request_base_url(), "https://proxy.example");
        }
    }

    /// A model is called by the name its owner gave it, then by the name
    /// its listing gives it, and whatever it is called it answers to.
    #[test]
    fn a_model_is_shown_by_its_owners_name_and_answers_to_it() {
        let mut model = ModelEndpointConfig {
            provider_id: "relay".into(),
            model_id: "vendor/big-model-20261001".into(),
            ..ModelEndpointConfig::default()
        };
        assert_eq!(
            model.shown_name(),
            None,
            "a model with no name goes by its key"
        );
        model.listed.name = Some("Vendor Big Model".into());
        assert_eq!(model.shown_name(), Some("Vendor Big Model"));
        model.aliases = vec!["Big one".into(), "big".into()];
        assert_eq!(model.shown_name(), Some("Big one"));

        let catalogue = ModelCatalogConfig {
            entries: HashMap::from([("relay:vendor/big-model-20261001".to_owned(), model)]),
            ..ModelCatalogConfig::default()
        };
        let (key, _) = catalogue
            .lookup("Big one")
            .expect("one model has the name")
            .expect("the name shown names the model");
        assert_eq!(key, "relay:vendor/big-model-20261001");
    }

    /// A switch a listing gives with no request field is served on
    /// OpenRouter, whose endpoint takes `reasoning.enabled`, and on a plain
    /// Chat Completions endpoint only once a field is named for it.
    #[test]
    fn a_listed_switch_without_a_field_is_served_where_the_endpoint_switches_itself() {
        let mut model = ModelEndpointConfig {
            listed: ListedCapabilities {
                effort: Some(swage_core::EffortCapability::Switch),
                ..ListedCapabilities::default()
            },
            ..ModelEndpointConfig::default()
        };
        assert_eq!(
            model.served_effort(&Protocol::OpenRouter),
            swage_core::EffortCapability::Switch
        );
        assert_eq!(
            model.served_effort(&Protocol::OpenAi),
            swage_core::EffortCapability::None
        );
        model.capabilities.effort_parameters = Some(EffortParameters {
            level: None,
            switch: Some(swage_protocol::client::settings::RequestParameter {
                key: "enable_thinking".into(),
                placement: swage_protocol::client::settings::ParameterPlacement::ChatTemplateKwargs,
            }),
            off_level: None,
        });
        assert_eq!(
            model.served_effort(&Protocol::OpenAi),
            swage_core::EffortCapability::Switch
        );
    }

    /// A listing that says the model does not reason answers that it takes
    /// no supplied reasoning; one that says it reasons leaves the protocol
    /// to answer, and the owner's own setting stands over either.
    #[test]
    fn a_listing_that_says_a_model_does_not_reason_answers_supplied_reasoning() {
        let protocol = Protocol::OpenAi;
        let listed = |reasons| ModelEndpointConfig {
            listed: ListedCapabilities {
                reasons,
                ..ListedCapabilities::default()
            },
            ..ModelEndpointConfig::default()
        };
        let none = listed(Some(false)).accepts_supplied_reasoning(&protocol);
        assert!(!none.answer);
        assert_eq!(none.source, CapabilitySource::Listing);
        for reasons in [Some(true), None] {
            let answer = listed(reasons).accepts_supplied_reasoning(&protocol);
            assert_eq!(answer.source, CapabilitySource::ProtocolDefault);
            assert_eq!(answer.answer, protocol.accepts_supplied_reasoning().0);
        }
        let mut own = listed(Some(false));
        own.capabilities.accepts_supplied_reasoning = Some(true);
        let answer = own.accepts_supplied_reasoning(&protocol);
        assert!(answer.answer);
        assert_eq!(answer.source, CapabilitySource::Model);
    }

    /// A listing that names a model's levels under a chat-template field
    /// with a switch beside them is served on a Responses endpoint as the
    /// levels and `off` alone: the Responses adapter puts effort only in
    /// `reasoning.effort`, so the fields are dropped and `off` goes out as
    /// that field's own `none`.
    #[test]
    fn a_listed_effort_field_and_switch_give_way_to_reasoning_effort_on_responses() {
        use swage_protocol::client::settings::{ParameterPlacement, RequestParameter};

        let levels = swage_core::EffortCapability::Levels {
            levels: vec![
                swage_core::Effort::Low,
                swage_core::Effort::Medium,
                swage_core::Effort::High,
            ],
            can_disable: true,
        };
        let field = |key: &str| RequestParameter {
            key: key.into(),
            placement: ParameterPlacement::ChatTemplateKwargs,
        };
        let model = ModelEndpointConfig {
            model_id: "open-model".into(),
            listed: ListedCapabilities {
                effort: Some(levels.clone()),
                effort_parameters: Some(EffortParameters {
                    level: Some(field("reasoning_effort")),
                    switch: Some(field("enable_thinking")),
                    off_level: None,
                }),
                ..ListedCapabilities::default()
            },
            ..ModelEndpointConfig::default()
        };
        assert_eq!(model.served_effort(&Protocol::OpenAiResponses), levels);
        assert_eq!(model.effort_parameters(&Protocol::OpenAiResponses), None);
        let off = swage_core::resolve_effort(
            swage_core::Effort::Off,
            &model.served_effort(&Protocol::OpenAiResponses),
        );
        assert_eq!(off.control, swage_core::EffortControl::Disabled);
        assert!(model.effort_parameters(&Protocol::OpenAi).is_some());
    }

    #[test]
    fn instruction_layout_round_trips_per_model_and_defaults_to_auto() {
        let model = ModelEndpointConfig {
            provider_id: "local".into(),
            model_id: "m".into(),
            ..Default::default()
        };
        assert!(!toml::to_string(&model).unwrap().contains("capabilities"));
        assert_eq!(
            model.capabilities.instruction_layout,
            InstructionLayout::Auto
        );
        for (layout, expected) in [
            ("single_system", InstructionLayout::SingleSystem),
            ("in_user_message", InstructionLayout::InUserMessage),
            ("auto", InstructionLayout::Auto),
        ] {
            let text = format!(
                "provider_id = 'local'\nmodel_id = 'm'\n[capabilities]\ninstruction_layout = '{layout}'"
            );
            let parsed: ModelEndpointConfig = toml::from_str(&text).unwrap();
            assert_eq!(parsed.capabilities.instruction_layout, expected);
            let saved = toml::to_string(&parsed).unwrap();
            assert_eq!(saved.contains("instruction_layout"), layout != "auto");
            assert_eq!(
                toml::from_str::<ModelEndpointConfig>(&saved).unwrap(),
                parsed
            );
        }
    }

    /// Unset, a model's reasoning is sent back on every request wherever
    /// its protocol's form is known and never through a plugin's adapter; a
    /// setting of its own takes precedence on supported protocols.
    #[test]
    fn reasoning_replay_defaults_by_protocol_and_a_setting_overrides_it() {
        let unset = ModelEndpointConfig::default();
        for protocol in [
            Protocol::OpenAi,
            Protocol::OpenAiResponses,
            Protocol::Anthropic,
            Protocol::Google,
            Protocol::OpenRouter,
        ] {
            assert_eq!(
                unset.reasoning_replay(&protocol, None),
                ReasoningReplay::EveryRequest,
                "{protocol:?}"
            );
        }
        for protocol in [Protocol::Codex, Protocol::Plugin] {
            assert_eq!(
                unset.reasoning_replay(&protocol, None),
                ReasoningReplay::Off,
                "{protocol:?}"
            );
        }

        let set = |replay| ModelEndpointConfig {
            capabilities: ModelCapabilitiesConfig {
                reasoning_replay: Some(replay),
                ..ModelCapabilitiesConfig::default()
            },
            ..ModelEndpointConfig::default()
        };
        assert_eq!(
            set(ReasoningReplay::Off).reasoning_replay(&Protocol::Anthropic, None),
            ReasoningReplay::Off
        );
        for protocol in [Protocol::Codex, Protocol::Plugin] {
            assert_eq!(
                set(ReasoningReplay::ToolRounds)
                    .reasoning_replay(&protocol, Some(ReasoningReplay::EveryRequest)),
                ReasoningReplay::Off,
            );
        }
    }

    /// Unset, only GPT models from GPT-5 on, other than the chat-tuned
    /// ones, are asked for short replies, and only on OpenAI's own Responses
    /// endpoint; a model's own setting stands anywhere.
    #[test]
    fn short_replies_default_by_model_and_endpoint_and_a_setting_overrides_them() {
        let responses = |base_url: Option<&str>| ProviderEndpointConfig {
            protocol: Protocol::OpenAiResponses,
            base_url: base_url.map(str::to_owned),
            ..ProviderEndpointConfig::default()
        };
        let model = |model_id: &str, short_replies| ModelEndpointConfig {
            model_id: model_id.into(),
            capabilities: ModelCapabilitiesConfig {
                short_replies,
                ..ModelCapabilitiesConfig::default()
            },
            ..ModelEndpointConfig::default()
        };
        let openai = responses(None);
        for (model_id, asked) in [
            ("gpt-5", true),
            ("gpt-5-mini", true),
            ("gpt-5-2025-08-07", true),
            ("gpt-5.6-luna", true),
            ("GPT-6.2-sol", true),
            ("gpt-5-chat-latest", false),
            ("gpt-4.1-mini", false),
            ("o3", false),
        ] {
            let answer = model(model_id, None).asks_for_short_replies(&openai);
            assert_eq!(answer.answer, asked, "{model_id}");
            assert!(answer.why().starts_with("The default"), "{model_id}");
        }
        for elsewhere in [
            responses(Some("https://gateway.example/v1")),
            responses(Some("http://api.openai.com.example:8080/v1")),
            ProviderEndpointConfig {
                protocol: Protocol::OpenAi,
                ..ProviderEndpointConfig::default()
            },
        ] {
            assert!(
                !model("gpt-5", None)
                    .asks_for_short_replies(&elsewhere)
                    .answer
            );
            let set = model("gpt-5", Some(true)).asks_for_short_replies(&elsewhere);
            assert!(set.answer);
            assert_eq!(set.why(), "This model's settings say so.");
        }
        let openai_with_port = responses(Some("https://user@api.openai.com:443/v1"));
        assert!(
            model("gpt-5", None)
                .asks_for_short_replies(&openai_with_port)
                .answer
        );
        assert!(
            !model("gpt-5", Some(false))
                .asks_for_short_replies(&openai)
                .answer
        );
    }

    /// Someone choosing a model's effort is told a change costs the cache
    /// for a Claude model, on Anthropic or relayed by another endpoint, and
    /// wherever the model's own row says so, and not where its row says
    /// otherwise.
    #[test]
    fn effort_choices_say_whether_a_change_costs_the_cache() {
        let unset = |model_id: &str| ModelEndpointConfig {
            model_id: model_id.to_owned(),
            ..ModelEndpointConfig::default()
        };
        for (protocol, model_id, costs) in [
            (Protocol::Anthropic, "claude-opus-5-5", true),
            (Protocol::OpenRouter, "anthropic/claude-sonnet-5-5", true),
            (Protocol::OpenAi, "anthropic.claude-haiku-5-5", true),
            (Protocol::OpenAi, "claude-sonnet-5-5", true),
            (Protocol::Plugin, "claude-opus-5-5", true),
            (Protocol::OpenAiResponses, "claude-sonnet-4-5", true),
            (
                Protocol::OpenAi,
                "us.anthropic.claude-sonnet-4-5-20250929-v1:0",
                true,
            ),
            (
                Protocol::OpenAi,
                "global.anthropic.claude-opus-5-5-v1:0",
                true,
            ),
            (
                Protocol::OpenAi,
                "arn:aws:bedrock:eu-west-1:123456789012:inference-profile/eu.anthropic.claude-haiku-5-5-v1:0",
                true,
            ),
            (
                Protocol::Google,
                "publishers/anthropic/models/claude-sonnet-4-5@20250929",
                true,
            ),
            (Protocol::OpenRouter, "anthropic/claude-opus-4.5", true),
            (Protocol::OpenAi, "us.anthropic.claudette-7b", false),
            (Protocol::OpenAi, "qwen3-32b", false),
            (Protocol::OpenAiResponses, "gpt-5.5", false),
            (Protocol::Google, "gemini-4-neon", false),
            (Protocol::OpenRouter, "openai/gpt-5.5", false),
            (Protocol::OpenRouter, "someone/claudette-7b", false),
            (Protocol::Codex, "gpt-5.5", false),
            (Protocol::Plugin, "local", false),
        ] {
            assert_eq!(
                unset(model_id).effort_choices(&protocol).change_costs_cache,
                costs,
                "{protocol:?} {model_id}"
            );
        }
        let set = |costs| ModelEndpointConfig {
            capabilities: ModelCapabilitiesConfig {
                effort_change_costs_cache: Some(costs),
                ..ModelCapabilitiesConfig::default()
            },
            ..ModelEndpointConfig::default()
        };
        assert!(
            set(true)
                .effort_choices(&Protocol::OpenRouter)
                .change_costs_cache
        );
        assert!(
            !set(false)
                .effort_choices(&Protocol::Anthropic)
                .change_costs_cache
        );
    }

    /// A listing's word on the cache stands where the model's settings say
    /// nothing, and gives way to them where they do.
    #[test]
    fn a_listed_cache_answer_stands_between_a_setting_and_the_protocol() {
        let listed = |costs| ModelEndpointConfig {
            model_id: "qwen3-32b".into(),
            listed: ListedCapabilities {
                effort_change_costs_cache: Some(costs),
                ..ListedCapabilities::default()
            },
            ..ModelEndpointConfig::default()
        };
        let answer = listed(true).effort_change_costs_cache(&Protocol::OpenAi);
        assert!(answer.answer);
        assert_eq!(answer.source, CapabilitySource::Listing);
        assert!(
            listed(true)
                .effort_choices(&Protocol::OpenAi)
                .change_costs_cache
        );
        let claude = ModelEndpointConfig {
            model_id: "anthropic/claude-opus-4.5".into(),
            ..listed(false)
        };
        assert!(
            !claude
                .effort_change_costs_cache(&Protocol::OpenRouter)
                .answer
        );
        let overridden = ModelEndpointConfig {
            capabilities: ModelCapabilitiesConfig {
                effort_change_costs_cache: Some(false),
                ..ModelCapabilitiesConfig::default()
            },
            ..listed(true)
        };
        let answer = overridden.effort_change_costs_cache(&Protocol::OpenAi);
        assert!(!answer.answer);
        assert_eq!(answer.source, CapabilitySource::Model);
    }

    /// The pattern every answer a check can find follows: a person's own
    /// answer, then what a check found, then the protocol's, with a check
    /// that could not tell held as not known.
    #[test]
    fn a_check_decides_an_answer_no_setting_gives_and_one_that_could_not_tell_is_not_known() {
        let checked_at = chrono::DateTime::UNIX_EPOCH;
        let checked = |answer| ModelEndpointConfig {
            checked: CheckedCapabilities {
                drops_earlier_reasoning: Some(Checked {
                    answer,
                    failed: false,
                    checked_at,
                }),
                ..CheckedCapabilities::default()
            },
            ..ModelEndpointConfig::default()
        };
        let chat = Protocol::OpenAi;
        let (protocol_says, _) = chat.drops_earlier_reasoning();
        assert!(protocol_says, "the check below finds otherwise");

        let unchecked = ModelEndpointConfig::default().drops_earlier_reasoning(&chat);
        assert_eq!(unchecked.source, CapabilitySource::ProtocolDefault);

        let found = checked(Some(false)).drops_earlier_reasoning(&chat);
        assert!(!found.answer);
        assert_eq!(found.source, CapabilitySource::Check);
        assert_eq!(
            found.why(),
            "A check of the model on its provider found so."
        );

        let could_not_tell = checked(None).drops_earlier_reasoning(&chat);
        assert_eq!(could_not_tell.source, CapabilitySource::NotKnown);
        assert_eq!(
            could_not_tell.answer, protocol_says,
            "a request is still built on the protocol's answer"
        );
        assert!(
            could_not_tell.why().starts_with("Not known: "),
            "{}",
            could_not_tell.why()
        );

        let mut own = checked(Some(false));
        own.capabilities.drops_earlier_reasoning = Some(true);
        let found = own.found_answers(&chat).drops_earlier_reasoning;
        assert_eq!(
            (found.answer, found.source),
            (false, CapabilitySource::Check),
            "what was found is still there to return to"
        );
        let own = own.drops_earlier_reasoning(&chat);
        assert!(own.answer, "a person's own answer wins over what was found");
        assert_eq!(own.source, CapabilitySource::Model);

        let answers = checked(Some(false)).answers(&chat);
        assert_eq!(
            answers.drops_earlier_reasoning.source,
            CapabilitySource::Check,
            "the row states the answer a turn reads"
        );
    }

    /// Which API a model on an `openai` provider is spoken to in: what the
    /// provider sets, then what asking found, then Chat Completions. Every
    /// answer about the protocol is then about that API.
    #[test]
    fn a_model_is_served_over_the_api_its_provider_sets_or_asking_found() {
        let checked = |answer: Option<OpenAiApi>| Checked {
            answer,
            failed: answer.is_none(),
            checked_at: chrono::DateTime::UNIX_EPOCH,
        };
        let provider = |protocol, api| ProviderEndpointConfig {
            protocol,
            api,
            ..ProviderEndpointConfig::default()
        };
        let responses = Some(checked(Some(OpenAiApi::Responses)));
        for (provider, found, served, source) in [
            (
                provider(Protocol::OpenAi, None),
                None,
                Protocol::OpenAi,
                Some(CapabilitySource::ProtocolDefault),
            ),
            (
                provider(Protocol::OpenAi, None),
                responses,
                Protocol::OpenAiResponses,
                Some(CapabilitySource::Check),
            ),
            (
                provider(Protocol::OpenAi, None),
                Some(checked(None)),
                Protocol::OpenAi,
                Some(CapabilitySource::NotKnown),
            ),
            (
                provider(Protocol::OpenAi, Some(OpenAiApi::ChatCompletions)),
                responses,
                Protocol::OpenAi,
                Some(CapabilitySource::Provider),
            ),
            (
                provider(Protocol::OpenAiResponses, None),
                None,
                Protocol::OpenAiResponses,
                Some(CapabilitySource::Provider),
            ),
            (
                provider(Protocol::Anthropic, None),
                None,
                Protocol::Anthropic,
                None,
            ),
        ] {
            let model = ModelEndpointConfig {
                served_api: provider.settled_api(found),
                ..ModelEndpointConfig::default()
            };
            assert_eq!(model.served_over(&provider.protocol), served);
            assert_eq!(
                model.api(&provider.protocol).map(|api| api.source),
                source,
                "{provider:?}"
            );
            assert_eq!(
                model.accepts_supplied_reasoning(&provider.protocol).answer,
                served == Protocol::OpenAi,
                "{provider:?}"
            );
        }
    }

    #[test]
    fn a_listing_s_statement_wins_over_a_check() {
        let checked = Some(Checked {
            answer: Some(false),
            failed: false,
            checked_at: chrono::DateTime::UNIX_EPOCH,
        });
        assert_eq!(
            Sourced::settle(None, Some(true), checked, true),
            Sourced {
                value: true,
                source: CapabilitySource::Listing
            }
        );
        assert_eq!(
            Sourced::settle(None, None, checked, true),
            Sourced {
                value: false,
                source: CapabilitySource::Check
            }
        );
    }

    /// Unset, only a Chat Completions model takes supplied reasoning and
    /// only an Anthropic model keeps earlier reasoning; a model's own
    /// setting stands on any protocol, and each answer says which it is.
    #[test]
    fn reasoning_answers_default_by_protocol_and_a_setting_overrides_them() {
        let unset = ModelEndpointConfig::default();
        for (protocol, accepts, drops) in [
            (Protocol::OpenAi, true, true),
            (Protocol::OpenAiResponses, false, true),
            (Protocol::Anthropic, false, false),
            (Protocol::Google, false, true),
            (Protocol::OpenRouter, false, true),
            (Protocol::Codex, false, true),
            (Protocol::Antigravity, false, true),
            (Protocol::ClaudeSubscription, false, true),
            (Protocol::Plugin, false, true),
        ] {
            let accepted = unset.accepts_supplied_reasoning(&protocol);
            let dropped = unset.drops_earlier_reasoning(&protocol);
            assert_eq!(accepted.answer, accepts, "{protocol:?}");
            assert_eq!(dropped.answer, drops, "{protocol:?}");
            assert!(
                accepted
                    .why()
                    .starts_with("The default for its provider's protocol: "),
                "{protocol:?}: {}",
                accepted.why()
            );
        }

        let set = ModelEndpointConfig {
            capabilities: ModelCapabilitiesConfig {
                accepts_supplied_reasoning: Some(true),
                drops_earlier_reasoning: Some(false),
                ..ModelCapabilitiesConfig::default()
            },
            ..ModelEndpointConfig::default()
        };
        for protocol in [Protocol::Anthropic, Protocol::Plugin] {
            let accepted = set.accepts_supplied_reasoning(&protocol);
            assert!(accepted.answer, "{protocol:?}");
            assert_eq!(accepted.why(), "This model's settings say so.");
            assert!(
                !set.drops_earlier_reasoning(&protocol).answer,
                "{protocol:?}"
            );
        }
    }

    /// Unset, a model reads images wherever its protocol's adapter can carry
    /// them; its own setting stands there, and over an adapter that cannot
    /// carry images the answer is no whatever the setting says.
    #[test]
    fn image_reading_defaults_to_the_adapter_and_cannot_exceed_it() {
        let unset = ModelEndpointConfig::default();
        for (protocol, reads) in [
            (Protocol::OpenAi, true),
            (Protocol::OpenAiResponses, true),
            (Protocol::Anthropic, true),
            (Protocol::Google, true),
            (Protocol::OpenRouter, true),
            (Protocol::Codex, false),
            (Protocol::Antigravity, true),
            (Protocol::ClaudeSubscription, true),
            (Protocol::Plugin, false),
        ] {
            assert_eq!(protocol.carries_images(), reads, "{protocol:?}");
            let answer = unset.reads_images(&protocol);
            assert_eq!(answer.answer, reads, "{protocol:?}");
        }
        let unset_answer = unset.reads_images(&Protocol::OpenAi);
        assert!(
            unset_answer
                .why
                .starts_with("The default for its provider's protocol: "),
            "{}",
            unset_answer.why
        );

        let set = |reads| ModelEndpointConfig {
            capabilities: ModelCapabilitiesConfig {
                reads_images: Some(reads),
                ..ModelCapabilitiesConfig::default()
            },
            ..ModelEndpointConfig::default()
        };
        let text_only = set(false).reads_images(&Protocol::OpenAi);
        assert!(!text_only.answer);
        assert_eq!(text_only.why, "This model's settings say so.");

        let beyond_the_adapter = set(true).reads_images(&Protocol::Plugin);
        assert!(!beyond_the_adapter.answer);
        assert!(
            beyond_the_adapter
                .why
                .starts_with("Its provider's protocol cannot carry images: "),
            "{}",
            beyond_the_adapter.why
        );
    }

    /// A listing that says only that a model reasons gives a switch to a
    /// model Swage documents no levels for, and leaves a model whose
    /// levels Swage knows those levels; a listing that names a switch's
    /// field, or an owner's switch, still decides.
    #[test]
    fn a_listing_saying_only_that_a_model_reasons_leaves_its_documented_levels() {
        use swage_core::EffortCapability;
        use swage_protocol::client::settings::{ParameterPlacement, RequestParameter};

        let reasons = |model_id: &str| ModelEndpointConfig {
            model_id: model_id.into(),
            listed: ListedCapabilities {
                reasons: Some(true),
                effort: Some(EffortCapability::Switch),
                ..ListedCapabilities::default()
            },
            ..ModelEndpointConfig::default()
        };
        for protocol in [
            Protocol::OpenAi,
            Protocol::OpenRouter,
            Protocol::OpenAiResponses,
        ] {
            for (id, model) in [
                ("gpt-5", "gpt-5"),
                ("openai/gpt-5.5", "gpt-5.5"),
                ("openai/gpt-6.2-sol", "gpt-6.2-sol"),
                ("openai/o3", "o3"),
                ("OpenAI/O4-mini", "o4-mini"),
            ] {
                let documented =
                    crate::effort_control::openai_model_effort_capability(model).unwrap();
                assert_eq!(
                    protocol.documented_effort_capability(id).as_ref(),
                    Some(&documented),
                    "{protocol:?} {id}"
                );
                assert_eq!(
                    reasons(id).served_effort(&protocol),
                    documented,
                    "{protocol:?} {id}"
                );
            }
            for id in ["openai/gpt-4o", "another/gpt-5", "openai/openai/o3"] {
                assert_eq!(
                    protocol.documented_effort_capability(id),
                    None,
                    "{protocol:?} {id}"
                );
            }
        }
        assert_eq!(
            reasons("glm-4.6").served_effort(&Protocol::OpenRouter),
            EffortCapability::Switch
        );
        // On Chat Completions a switch needs a field to go in.
        assert_eq!(
            reasons("glm-4.6").served_effort(&Protocol::OpenAi),
            EffortCapability::None
        );

        let mut named_field = reasons("gpt-5");
        named_field.listed.effort_parameters = Some(EffortParameters {
            level: None,
            switch: Some(RequestParameter {
                key: "enable_thinking".into(),
                placement: ParameterPlacement::ChatTemplateKwargs,
            }),
            off_level: None,
        });
        assert_eq!(
            named_field.served_effort(&Protocol::OpenAi),
            EffortCapability::Switch
        );
        let mut owners = reasons("openai/gpt-5");
        owners.capabilities.effort = Some(EffortCapability::Switch);
        assert_eq!(
            owners.served_effort(&Protocol::OpenRouter),
            EffortCapability::Switch
        );
    }

    /// A listing that says reasoning starts on or off gives that as the
    /// switch's position, so it is the turn's default only where the switch
    /// is what serves the model; where documented levels serve it instead,
    /// the listing named none of them, and an owner's default still stands.
    #[test]
    fn a_listing_switch_default_is_never_sent_as_a_level() {
        use swage_core::{Effort, EffortCapability};

        let starts = |model_id: &str, default: Effort| ModelEndpointConfig {
            model_id: model_id.into(),
            listed: ListedCapabilities {
                reasons: Some(true),
                effort: Some(EffortCapability::Switch),
                default_effort: Some(default),
                ..ListedCapabilities::default()
            },
            ..ModelEndpointConfig::default()
        };
        for default in [Effort::SWITCH_ON, Effort::Off] {
            for protocol in [Protocol::OpenRouter, Protocol::OpenAiResponses] {
                assert_eq!(
                    starts("gpt-5", default).default_effort_in_force(&protocol),
                    None,
                    "{protocol:?} {default:?}"
                );
            }
            assert_eq!(
                starts("glm-4.6", default)
                    .default_effort_in_force(&Protocol::OpenRouter)
                    .map(|default| default.value),
                Some(default)
            );
        }
        let mut owners = starts("gpt-5", Effort::SWITCH_ON);
        owners.default_effort = Some(Effort::Low);
        assert_eq!(
            owners
                .default_effort_in_force(&Protocol::OpenRouter)
                .map(|default| default.value),
            Some(Effort::Low)
        );
    }

    /// Each value a model is served with comes from its own setting, else
    /// what its provider's listing declares, else the protocol's default,
    /// and says which; clearing the own setting falls back to the listing.
    #[test]
    fn a_model_setting_wins_over_its_listing_which_wins_over_the_protocol() {
        use swage_core::{Effort, EffortCapability};
        use swage_protocol::client::settings::{ParameterPlacement, RequestParameter};

        let listed = ListedCapabilities {
            context_window: Some(262_144),
            output_limit: Some(32_768),
            reads_images: Some(false),
            supports_tools: Some(false),
            effort: Some(EffortCapability::Switch),
            default_effort: Some(Effort::Medium),
            effort_parameters: Some(EffortParameters {
                level: None,
                switch: Some(RequestParameter {
                    key: "enable_thinking".into(),
                    placement: ParameterPlacement::ChatTemplateKwargs,
                }),
                off_level: None,
            }),
            reasoning_replay: Some(ReasoningReplay::ToolRounds),
            ..ListedCapabilities::default()
        };
        let model = ModelEndpointConfig {
            model_id: "local".into(),
            listed,
            ..ModelEndpointConfig::default()
        };
        let chat = Protocol::OpenAi;

        assert_eq!(
            model.context_window_in_force(),
            Some(Sourced {
                value: 262_144,
                source: CapabilitySource::Listing
            })
        );
        assert_eq!(model.output_limit_in_force().unwrap().value, 32_768);
        assert_eq!(
            model.default_effort_in_force(&chat).unwrap().value,
            Effort::Medium
        );
        let images = model.reads_images(&chat);
        assert!(!images.answer);
        assert_eq!(images.source, CapabilitySource::Listing);
        assert_eq!(images.why, "Its provider's model listing says so.");
        let tools = model.supports_tools(&chat);
        assert!(!tools.answer);
        assert_eq!(tools.source, CapabilitySource::Listing);
        assert_eq!(
            model.reasoning_replay_in_force(&chat, Some(ReasoningReplay::Off)),
            Sourced {
                value: ReasoningReplay::ToolRounds,
                source: CapabilitySource::Listing
            }
        );
        // A switch is served where the listing names the field that switches it.
        assert_eq!(model.served_effort(&chat), EffortCapability::Switch);
        // The Responses adapter puts effort only in its own field, so the
        // listing's fields are not used and a switch cannot be served.
        assert_eq!(model.effort_parameters(&Protocol::OpenAiResponses), None);
        assert_eq!(
            model.served_effort(&Protocol::OpenAiResponses),
            EffortCapability::None
        );

        let mut own = model.clone();
        own.context_window = Some(8192);
        own.default_effort = Some(Effort::High);
        own.capabilities.reads_images = Some(true);
        own.capabilities.supports_tools = Some(true);
        own.capabilities.reasoning_replay = Some(ReasoningReplay::Off);
        own.capabilities.effort = Some(EffortCapability::Levels {
            levels: vec![Effort::Low],
            can_disable: true,
        });
        assert_eq!(
            own.context_window_in_force(),
            Some(Sourced {
                value: 8192,
                source: CapabilitySource::Model
            })
        );
        assert_eq!(
            own.default_effort_in_force(&chat).unwrap().value,
            Effort::High
        );
        assert_eq!(own.reads_images(&chat).source, CapabilitySource::Model);
        assert!(own.supports_tools(&chat).answer);
        assert_eq!(
            own.reasoning_replay_in_force(&chat, None).source,
            CapabilitySource::Model
        );
        assert!(matches!(
            own.served_effort(&chat),
            EffortCapability::Levels { .. }
        ));

        let unlisted = ModelEndpointConfig::default();
        let tools = unlisted.supports_tools(&chat);
        assert!(tools.answer);
        assert_eq!(tools.source, CapabilitySource::ProtocolDefault);
        assert_eq!(unlisted.context_window_in_force(), None);
        assert_eq!(
            unlisted.reasoning_replay_in_force(&chat, Some(ReasoningReplay::Off)),
            Sourced::protocol(ReasoningReplay::Off)
        );
    }

    /// The configuration file holds what the owner decided about a model,
    /// a switched-off model included, and nothing a listing declared: the
    /// listings are saved apart and taken again when the catalogue is
    /// served.
    #[test]
    fn a_row_writes_what_the_owner_decided_and_no_listing() {
        let model = ModelEndpointConfig {
            provider_id: "p".into(),
            model_id: "m".into(),
            aliases: vec!["em".into()],
            offered: false,
            listed: ListedCapabilities {
                name: Some("Model M".into()),
                supports_tools: Some(false),
                ..ListedCapabilities::default()
            },
            missing_from_listing: true,
            from_listing: true,
            ..ModelEndpointConfig::default()
        };
        let body = toml::to_string(&model).unwrap();
        assert!(body.contains("offered = false"), "{body}");
        assert!(
            !body.contains("Model M") && !body.contains("missing"),
            "{body}"
        );
        let read: ModelEndpointConfig = toml::from_str(&body).unwrap();
        assert_eq!(
            read,
            ModelEndpointConfig {
                listed: ListedCapabilities::default(),
                missing_from_listing: false,
                from_listing: false,
                ..model
            }
        );

        let offered = ModelEndpointConfig {
            provider_id: "p".into(),
            model_id: "m".into(),
            ..ModelEndpointConfig::default()
        };
        let body = toml::to_string(&offered).unwrap();
        assert!(!body.contains("offered"), "{body}");
        assert!(
            toml::from_str::<ModelEndpointConfig>(&body)
                .unwrap()
                .offered
        );
    }

    /// A session's model is named by its catalogue key and answered from
    /// its provider's protocol; a session whose model names no configured
    /// provider has none to read.
    #[test]
    fn the_session_model_is_the_default_catalogue_entry_on_its_provider() {
        let (models, providers) = route_catalogues();
        let config = ResolvedConfig {
            providers,
            models,
            ..ResolvedConfig::default()
        };
        let model = config.session_model().expect("a configured model");
        assert_eq!(model.model, "house");
        assert!(!model.accepts_supplied_reasoning.answer);
        assert!(!model.drops_earlier_reasoning.answer);
        assert!(model.reads_images.answer);

        let mut unrouted = config.clone();
        unrouted.providers.entries.clear();
        assert_eq!(unrouted.session_model(), None);
    }

    fn route_catalogues() -> (ModelCatalogConfig, ProviderCatalogConfig) {
        let mut models = ModelCatalogConfig {
            default: "house".into(),
            entries: HashMap::new(),
            ..Default::default()
        };
        models.entries.insert(
            "house".into(),
            ModelEndpointConfig {
                provider_id: "proxy".into(),
                model_id: "house-1".into(),
                aliases: vec!["cheap".into()],
                context_window: None,
                generation_preset: None,
                default_effort: None,
                capabilities: ModelCapabilitiesConfig::default(),
                listed: Default::default(),
                checked: CheckedCapabilities::default(),
                missing_from_listing: false,
                offered: true,
                from_listing: false,
                served_api: None,
            },
        );
        models.entries.insert(
            "metered".into(),
            ModelEndpointConfig {
                provider_id: "vendor".into(),
                model_id: "vendor-1".into(),
                aliases: Vec::new(),
                context_window: None,
                generation_preset: None,
                default_effort: None,
                capabilities: ModelCapabilitiesConfig::default(),
                listed: Default::default(),
                checked: CheckedCapabilities::default(),
                missing_from_listing: false,
                offered: true,
                from_listing: false,
                served_api: None,
            },
        );

        let mut providers = ProviderCatalogConfig {
            default: "proxy".into(),
            entries: HashMap::new(),
        };
        providers.entries.insert(
            "proxy".into(),
            ProviderEndpointConfig {
                protocol: Protocol::Anthropic,
                base_url: Some("http://proxy.invalid".into()),
                worker_staleness_threshold_ms: Some(600_000),
                ..Default::default()
            },
        );
        providers.entries.insert(
            "vendor".into(),
            ProviderEndpointConfig {
                protocol: Protocol::Anthropic,
                base_url: Some("http://vendor.invalid".into()),
                ..Default::default()
            },
        );
        (models, providers)
    }

    #[test]
    fn provider_route_resolves_by_id_alias_and_default() {
        let (models, providers) = route_catalogues();

        let by_id = resolve_provider_route(&models, &providers, Some("house")).expect("by id");
        assert_eq!(by_id.provider_id, "proxy");
        assert_eq!(by_id.model.model_id, "house-1");
        assert_eq!(by_id.endpoint.worker_staleness_threshold_ms, Some(600_000));

        let by_alias = resolve_provider_route(&models, &providers, Some("cheap")).expect("alias");
        assert_eq!(by_alias.provider_id, "proxy");
        assert_eq!(by_alias.model.model_id, "house-1");

        let by_default = resolve_provider_route(&models, &providers, None).expect("default");
        assert_eq!(by_default.provider_id, "proxy");
    }

    #[test]
    fn provider_route_is_per_route_and_absent_for_an_unknown_model() {
        let (models, providers) = route_catalogues();

        let metered = resolve_provider_route(&models, &providers, Some("metered")).expect("route");
        assert_eq!(metered.provider_id, "vendor");
        assert_eq!(
            metered.endpoint.worker_staleness_threshold_ms, None,
            "a route that declares no threshold does not inherit another route's"
        );

        assert!(resolve_provider_route(&models, &providers, Some("absent")).is_none());
    }

    #[test]
    fn an_owner_effort_control_excludes_a_listed_default_it_cannot_serve() {
        let model = ModelEndpointConfig {
            capabilities: ModelCapabilitiesConfig {
                effort: Some(swage_core::EffortCapability::Levels {
                    levels: vec![swage_core::Effort::Low],
                    can_disable: false,
                }),
                ..Default::default()
            },
            listed: crate::ListedCapabilities {
                effort: Some(swage_core::EffortCapability::Levels {
                    levels: vec![swage_core::Effort::Low, swage_core::Effort::High],
                    can_disable: false,
                }),
                default_effort: Some(swage_core::Effort::High),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(model.effort_choices(&Protocol::OpenAi).listed_default, None);
        assert!(model.default_effort_in_force(&Protocol::OpenAi).is_none());
    }

    #[test]
    fn effort_choices_name_the_default_a_turn_is_served() {
        use swage_core::{Effort, EffortCapability};
        let levels = |levels: &[Effort]| EffortCapability::Levels {
            levels: levels.to_vec(),
            can_disable: false,
        };
        let model = |own: Option<Effort>, listed: Option<Effort>| ModelEndpointConfig {
            default_effort: own,
            capabilities: ModelCapabilitiesConfig {
                effort: Some(levels(&[Effort::Low, Effort::Medium, Effort::High])),
                ..Default::default()
            },
            listed: crate::ListedCapabilities {
                effort: Some(levels(&[Effort::Low, Effort::Medium, Effort::High])),
                default_effort: listed,
                ..Default::default()
            },
            ..Default::default()
        };
        let served =
            |model: &ModelEndpointConfig| model.effort_choices(&Protocol::OpenAi).served_default;

        assert_eq!(
            served(&model(None, Some(Effort::Medium))),
            Some(Effort::Medium),
            "the listing's default where the model's row names none"
        );
        assert_eq!(
            served(&model(Some(Effort::High), Some(Effort::Medium))),
            Some(Effort::High),
            "the model's own default over its listing's"
        );
        assert_eq!(
            served(&model(Some(Effort::Max), None)),
            Some(Effort::High),
            "a default the model lacks, as the level it is clamped to"
        );
        assert_eq!(
            served(&model(None, None)),
            None,
            "no default named anywhere: the provider decides"
        );

        let switched = ModelEndpointConfig {
            default_effort: Some(Effort::Low),
            capabilities: ModelCapabilitiesConfig {
                effort: Some(EffortCapability::Switch),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            switched
                .effort_choices(&Protocol::OpenRouter)
                .served_default,
            Some(Effort::Low),
            "a switch's default is the level asked, which reads as on"
        );
        let takes_none = ModelEndpointConfig {
            default_effort: Some(Effort::High),
            capabilities: ModelCapabilitiesConfig {
                effort: Some(EffortCapability::None),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            served(&takes_none),
            None,
            "a model that takes no effort setting is sent none"
        );
    }

    #[test]
    fn server_config_defaults() {
        let cfg = ServerConfig::default();
        assert_eq!(cfg.host, "127.0.0.1");
        assert_eq!(cfg.port, 3000);
    }

    #[test]
    fn sandbox_config_defaults() {
        let cfg = SandboxConfig::default();
        assert!(cfg.enabled);
        assert!(!cfg.allow_degraded_execution);
    }

    #[test]
    fn logging_config_defaults() {
        let cfg = LoggingConfig::default();
        assert_eq!(cfg.level, LogLevel::Info);
    }

    #[test]
    fn resolved_config_defaults() {
        let cfg = ResolvedConfig::default();
        assert_eq!(cfg.server.host, "127.0.0.1");
        assert_eq!(cfg.server.port, 3000);
        assert_eq!(cfg.providers.default, "");
        assert!(cfg.providers.entries.is_empty());
        assert_eq!(cfg.models.default, "");
        assert!(cfg.models.entries.is_empty());
        assert_eq!(cfg.default_model_id(), "");
        assert!(cfg.sandbox.enabled);
        assert!(!cfg.sandbox.allow_degraded_execution);
        assert_eq!(cfg.logging.level, LogLevel::Info);
        assert_eq!(cfg.instructions, "");
    }

    #[test]
    fn tool_config_defaults() {
        let cfg = ToolConfig::default();
        assert_eq!(cfg.shell_timeout_secs, 300);
        assert_eq!(cfg.max_output_bytes, 100_000);
        assert_eq!(cfg.search, None);
    }

    #[test]
    fn search_provider_config_fields() {
        let cfg: SearchProviderConfig = serde_json::from_value(serde_json::json!({
            "provider_type": "searxng", "base_url": "http://localhost:8080"
        }))
        .unwrap();
        let encoded = serde_json::to_value(&cfg).unwrap();
        assert_eq!(
            encoded,
            serde_json::json!({
                "provider_type": "searxng", "base_url": "http://localhost:8080"
            })
        );
    }

    #[test]
    fn resolved_config_includes_tool_config() {
        let cfg = ResolvedConfig::default();
        assert_eq!(cfg.runtime.tools.shell_timeout_secs, 300);
        assert_eq!(cfg.runtime.tools.max_output_bytes, 100_000);
        assert_eq!(cfg.runtime.tools.search, None);
    }

    #[test]
    fn context_config_defaults() {
        let cfg = ContextConfig::default();
        assert_eq!(cfg.assembly, "default");
        assert!(cfg.alternatives.is_empty());
        assert_eq!(cfg.timeout, 5);
        assert_eq!(cfg.budget, None);
    }

    #[test]
    fn context_config_serialise_round_trip() {
        let original = ContextConfig {
            assembly: "custom".to_string(),
            alternatives: vec!["alternate".to_string()],
            timeout: 10,
            budget: Some(4096),
            compaction_threshold: Some(
                swage_protocol::client::settings::CompactionThresholdConfig::Messages(12),
            ),
            diagnose_failures: true,
            diagnosis_reader_model: Some("reader".to_string()),
            diagnosis_synthesis_model: Some("synthesis".to_string()),
        };
        let serialised = toml::to_string(&original).expect("serialise failed");
        let restored: ContextConfig = toml::from_str(&serialised).expect("deserialise failed");
        assert_eq!(original, restored);
    }

    #[test]
    fn context_config_default_round_trip() {
        let original = ContextConfig::default();
        let serialised = toml::to_string(&original).expect("serialise failed");
        let restored: ContextConfig = toml::from_str(&serialised).expect("deserialise failed");
        assert_eq!(original, restored);
    }

    #[test]
    fn resolved_config_includes_context() {
        let cfg = ResolvedConfig::default();
        assert_eq!(cfg.runtime.context.assembly, "default");
        assert_eq!(cfg.runtime.context.timeout, 5);
        assert_eq!(cfg.runtime.context.budget, None);
    }

    // --- PricingConfig tests ---

    #[test]
    fn pricing_config_default_is_empty() {
        let cfg = PricingConfig::default();
        assert!(cfg.models.is_empty());
    }

    #[test]
    fn compute_cost_returns_none_for_unknown_model() {
        let cfg = PricingConfig::default();
        assert_eq!(cfg.compute_cost("unknown-model", 1000, 500), None);
    }

    #[test]
    fn compute_cost_returns_correct_value() {
        let mut cfg = PricingConfig::default();
        cfg.models.insert(
            "test-model".to_string(),
            ModelPricing {
                input_price_per_mtok: 300,
                output_price_per_mtok: 1500,
                ..Default::default()
            },
        );
        // input:  1_000_000 * 300  / 1_000_000 = 300
        // output:   500_000 * 1500 / 1_000_000 = 750
        // total: 1050
        assert_eq!(
            cfg.compute_cost("test-model", 1_000_000, 500_000),
            Some(1050)
        );
    }

    #[test]
    fn compute_cost_zero_tokens_is_zero() {
        let mut cfg = PricingConfig::default();
        cfg.models.insert(
            "m".to_string(),
            ModelPricing {
                input_price_per_mtok: 300,
                output_price_per_mtok: 1500,
                ..Default::default()
            },
        );
        assert_eq!(cfg.compute_cost("m", 0, 0), Some(0));
    }

    #[test]
    fn reported_cost_requires_only_cache_counts_that_can_change_the_bill() {
        use swage_protocol::provider::TokenUsage;

        let mut config = PricingConfig::default();
        config.models.insert(
            "m".into(),
            ModelPricing {
                input_price_per_mtok: 10_000_000,
                cache_read_price_per_mtok: Some(1_000_000),
                cache_write_price_per_mtok: Some(12_000_000),
                cache_write_long_price_per_mtok: Some(20_000_000),
                ..Default::default()
            },
        );
        let price = |input, read, written, long| {
            config.reported_cost(
                "m",
                &TokenUsage::new(input, 0).with_cache(read, written, long),
            )
        };
        assert_eq!(price(1_000_000, None, None, None), None);
        assert_eq!(price(1_000_000, None, Some(0), None), None);
        assert_eq!(price(1_000_000, Some(0), None, None), None);
        assert_eq!(price(1_000_000, Some(0), Some(0), None), Some(10_000_000));
        assert_eq!(price(100, Some(10), Some(50), None), None);
        assert_eq!(price(100, Some(10), Some(50), Some(0)), Some(1010));
        assert_eq!(price(100, Some(10), Some(50), Some(20)), Some(1170));
        assert_eq!(price(100, Some(100), None, None), Some(100));
        assert_eq!(price(100, None, None, Some(100)), Some(2000));
        assert_eq!(price(0, None, None, None), Some(0));
        assert_eq!(price(100, Some(100), Some(1), None), None);
        let model = config.models.get_mut("m").unwrap();
        model.cache_read_price_per_mtok = None;
        model.cache_write_price_per_mtok = None;
        let usage = TokenUsage::new(100, 0);
        assert_eq!(config.reported_cost("m", &usage), None);
        config
            .models
            .get_mut("m")
            .unwrap()
            .cache_write_long_price_per_mtok = None;
        assert_eq!(config.reported_cost("m", &usage), Some(1000));
    }

    #[test]
    fn cached_input_is_priced_at_the_models_cache_prices() {
        use swage_protocol::client::runtime_settings::CachedInput;

        let mut cfg = PricingConfig::default();
        cfg.models.insert(
            "cached".to_string(),
            ModelPricing {
                input_price_per_mtok: 300,
                output_price_per_mtok: 1500,
                cache_read_price_per_mtok: Some(30),
                cache_write_price_per_mtok: Some(375),
                cache_write_long_price_per_mtok: Some(600),
            },
        );
        // Of a million input tokens: 700_000 read, 200_000 written of which
        // 100_000 for the longer lifetime, and 100_000 neither.
        // uncached: 100_000 * 300 = 30_000_000
        // read:     700_000 * 30  = 21_000_000
        // written:  100_000 * 375 = 37_500_000
        // longer:   100_000 * 600 = 60_000_000
        // input: 148_500_000 / 1_000_000 = 148; output: 750
        let cached = CachedInput {
            read: 700_000,
            written: 200_000,
            written_for_longer: 100_000,
        };
        assert_eq!(
            cfg.compute_cost_with_cache("cached", 1_000_000, 500_000, cached),
            Some(898)
        );
        // Nothing cached costs what the call cost before caches were counted.
        assert_eq!(
            cfg.compute_cost_with_cache("cached", 1_000_000, 500_000, CachedInput::default()),
            cfg.compute_cost("cached", 1_000_000, 500_000)
        );
    }

    #[test]
    fn cached_input_without_a_cache_price_is_priced_as_input() {
        use swage_protocol::client::runtime_settings::CachedInput;

        let mut cfg = PricingConfig::default();
        cfg.models.insert(
            "plain".to_string(),
            ModelPricing {
                input_price_per_mtok: 300,
                output_price_per_mtok: 1500,
                ..Default::default()
            },
        );
        cfg.models.insert(
            "writes-priced".to_string(),
            ModelPricing {
                input_price_per_mtok: 300,
                output_price_per_mtok: 1500,
                cache_write_price_per_mtok: Some(375),
                ..Default::default()
            },
        );
        let cached = CachedInput {
            read: 600_000,
            written: 400_000,
            written_for_longer: 400_000,
        };
        assert_eq!(
            cfg.compute_cost_with_cache("plain", 1_000_000, 0, cached),
            cfg.compute_cost("plain", 1_000_000, 0)
        );
        // A longer write with no price of its own is priced as any write:
        // 600_000 * 300 + 400_000 * 375 = 330_000_000.
        assert_eq!(
            cfg.compute_cost_with_cache("writes-priced", 1_000_000, 0, cached),
            Some(330)
        );
    }

    #[test]
    fn cache_counts_beyond_the_input_are_counted_no_further_than_it() {
        use swage_protocol::client::runtime_settings::CachedInput;

        let mut cfg = PricingConfig::default();
        cfg.models.insert(
            "cached".to_string(),
            ModelPricing {
                input_price_per_mtok: 300,
                output_price_per_mtok: 0,
                cache_read_price_per_mtok: Some(30),
                cache_write_price_per_mtok: Some(375),
                ..Default::default()
            },
        );
        let overstated = CachedInput {
            read: 2_000_000,
            written: 500_000,
            written_for_longer: 900_000,
        };
        // All of the million tokens read from the cache, none left to write.
        assert_eq!(
            cfg.compute_cost_with_cache("cached", 1_000_000, 0, overstated),
            Some(30)
        );
    }

    #[test]
    fn resolved_config_includes_empty_pricing() {
        let cfg = ResolvedConfig::default();
        assert!(cfg.runtime.pricing.models.is_empty());
    }

    // --- ObservabilityConfig tests ---

    #[test]
    fn observability_config_default_force_on_is_false() {
        let cfg = ObservabilityConfig::default();
        assert!(!cfg.force_on);
    }

    #[test]
    fn resolved_config_includes_observability_default() {
        let cfg = ResolvedConfig::default();
        assert!(!cfg.runtime.observability.force_on);
    }

    #[test]
    fn observability_config_toml_round_trip() {
        let original = ObservabilityConfig { force_on: true };
        let serialised = toml::to_string(&original).expect("serialise failed");
        let restored: ObservabilityConfig =
            toml::from_str(&serialised).expect("deserialise failed");
        assert!(restored.force_on);
    }

    // --- RequireApprovalEntry tests ---

    #[test]
    fn require_approval_entry_from_plain_string() {
        // TOML requires top-level tables, so use a wrapper for array entries.
        #[derive(Debug, Deserialize)]
        struct W {
            items: Vec<RequireApprovalEntry>,
        }
        let w: W = toml::from_str(r#"items = ["write_file"]"#).unwrap();
        assert_eq!(w.items.len(), 1);
        assert_eq!(w.items[0].tool_name(), "write_file");
    }

    #[test]
    fn require_approval_entry_from_object_minimal() {
        let toml_str = r#"tool = "execute_command""#;
        let entry: RequireApprovalEntry = toml::from_str(toml_str).unwrap();
        assert_eq!(entry.tool_name(), "execute_command");
    }

    #[test]
    fn require_approval_entry_from_object_full() {
        let toml_str = r#"
tool = "execute_command"
timeout = 600
timeout_policy = "interrupt"
"#;
        let entry: RequireApprovalEntry = toml::from_str(toml_str).unwrap();
        assert_eq!(entry.tool_name(), "execute_command");
        if let RequireApprovalEntry::WithOptions(RequireApprovalOptions {
            timeout,
            timeout_policy,
            ..
        }) = &entry
        {
            assert_eq!(*timeout, Some(600));
            assert_eq!(*timeout_policy, Some(ApprovalTimeoutPolicy::Interrupt));
        } else {
            panic!("expected WithOverrides variant");
        }
    }

    #[test]
    fn require_approval_entry_object_reject_policy() {
        let toml_str = r#"
tool = "deploy"
timeout_policy = "reject"
"#;
        let entry: RequireApprovalEntry = toml::from_str(toml_str).unwrap();
        assert_eq!(entry.tool_name(), "deploy");
        if let RequireApprovalEntry::WithOptions(RequireApprovalOptions {
            timeout,
            timeout_policy,
            ..
        }) = &entry
        {
            assert!(timeout.is_none());
            assert_eq!(*timeout_policy, Some(ApprovalTimeoutPolicy::Reject));
        } else {
            panic!("expected WithOverrides variant");
        }
    }

    #[test]
    fn require_approval_entry_tool_name_both_variants() {
        let simple = RequireApprovalEntry::Simple("bash".to_string());
        assert_eq!(simple.tool_name(), "bash");

        let overrides = RequireApprovalEntry::WithOptions(RequireApprovalOptions {
            tool: "deploy".to_string(),
            timeout: None,
            timeout_policy: None,
        });
        assert_eq!(overrides.tool_name(), "deploy");
    }

    #[test]
    fn require_approval_entry_toml_round_trip_string() {
        // String entries round-trip through a wrapping table since TOML
        // requires a top-level table for serialisation.
        #[derive(Debug, Serialize, Deserialize, PartialEq)]
        struct Wrapper {
            entries: Vec<RequireApprovalEntry>,
        }
        let original = Wrapper {
            entries: vec![RequireApprovalEntry::Simple("write_file".to_string())],
        };
        let serialised = toml::to_string(&original).expect("serialise failed");
        let restored: Wrapper = toml::from_str(&serialised).expect("deserialise failed");
        assert_eq!(original, restored);
    }

    #[test]
    fn require_approval_entry_toml_round_trip_object() {
        #[derive(Debug, Serialize, Deserialize, PartialEq)]
        struct Wrapper {
            entries: Vec<RequireApprovalEntry>,
        }
        let original = Wrapper {
            entries: vec![RequireApprovalEntry::WithOptions(RequireApprovalOptions {
                tool: "execute_command".to_string(),
                timeout: Some(600),
                timeout_policy: Some(ApprovalTimeoutPolicy::Interrupt),
            })],
        };
        let serialised = toml::to_string(&original).expect("serialise failed");
        let restored: Wrapper = toml::from_str(&serialised).expect("deserialise failed");
        assert_eq!(original, restored);
    }

    #[test]
    fn require_approval_entry_toml_round_trip_mixed() {
        #[derive(Debug, Serialize, Deserialize, PartialEq)]
        struct Wrapper {
            entries: Vec<RequireApprovalEntry>,
        }
        let original = Wrapper {
            entries: vec![
                RequireApprovalEntry::Simple("write_file".to_string()),
                RequireApprovalEntry::WithOptions(RequireApprovalOptions {
                    tool: "execute_command".to_string(),
                    timeout: Some(600),
                    timeout_policy: Some(ApprovalTimeoutPolicy::Interrupt),
                }),
            ],
        };
        let serialised = toml::to_string(&original).expect("serialise failed");
        let restored: Wrapper = toml::from_str(&serialised).expect("deserialise failed");
        assert_eq!(original, restored);
    }

    // --- ToolPermissionConfig tests ---

    #[test]
    fn tool_permission_config_default_grants_everything_and_asks_nothing() {
        let cfg = ToolPermissionConfig::default();
        assert_eq!(cfg.allow, vec!["*".to_string()]);
        assert!(cfg.deny.is_empty());
        assert_eq!(
            cfg.bundles.get("browsing").expect("browsing bundle"),
            &vec![
                "browser_navigate".to_string(),
                "browser_snapshot".to_string(),
                "browser_hand_over".to_string()
            ]
        );
        assert_eq!(
            cfg.bundles
                .get("browser_actions")
                .expect("browser action bundle"),
            &vec!["browser_act".to_string()]
        );
        assert_eq!(
            cfg.bundles.get("logins").expect("logins bundle"),
            &vec!["login".to_string()]
        );
        // The schedule tools are grantable as one unit.
        assert_eq!(
            cfg.bundles.get("scheduling").expect("scheduling bundle"),
            &vec!["schedule".to_string(), "wake_me_later".to_string()]
        );
        assert_eq!(
            cfg.bundles
                .get("knowledge-curation")
                .expect("knowledge curation bundle"),
            &vec!["knowledge_curate".to_string()]
        );
        assert_eq!(
            cfg.bundles
                .get("knowledge-citation")
                .expect("knowledge citation bundle"),
            &vec!["knowledge_cite".to_string()]
        );
        assert_eq!(
            cfg.bundles
                .get("knowledge-read")
                .expect("knowledge read bundle"),
            &vec![
                "knowledge_search".to_string(),
                "knowledge_orient".to_string()
            ]
        );
        assert_eq!(
            cfg.bundles
                .get("knowledge-orientation-curation")
                .expect("knowledge orientation curation bundle"),
            &vec!["knowledge_curate_orientation".to_string()]
        );
        assert!(
            cfg.require_approval.is_empty(),
            "nothing inside the workspace asks by default"
        );
    }

    #[test]
    fn tool_permission_config_require_approval_simple_entry_toml_round_trip() {
        let original = ToolPermissionConfig {
            allow: vec!["*".into()],
            deny: vec![],
            bundles: Default::default(),
            require_approval: vec![RequireApprovalEntry::Simple("write_file".into())],
        };
        let serialised = toml::to_string(&original).expect("serialise failed");
        let restored: ToolPermissionConfig =
            toml::from_str(&serialised).expect("deserialise failed");
        assert_eq!(original, restored);
        assert_eq!(restored.require_approval[0].tool_name(), "write_file");
    }

    #[test]
    fn tool_permission_config_require_approval_with_options_toml_round_trip() {
        use swage_core::ApprovalTimeoutPolicy;
        let original = ToolPermissionConfig {
            allow: vec!["*".into()],
            deny: vec![],
            bundles: Default::default(),
            require_approval: vec![RequireApprovalEntry::WithOptions(RequireApprovalOptions {
                tool: "execute_command".into(),
                timeout: Some(600),
                timeout_policy: Some(ApprovalTimeoutPolicy::Interrupt),
            })],
        };
        let serialised = toml::to_string(&original).expect("serialise failed");
        let restored: ToolPermissionConfig =
            toml::from_str(&serialised).expect("deserialise failed");
        assert_eq!(original, restored);
        assert_eq!(restored.require_approval[0].tool_name(), "execute_command");
    }

    #[test]
    fn tool_permission_config_default_round_trips_toml() {
        let original = ToolPermissionConfig::default();
        let serialised = toml::to_string(&original).expect("serialise failed");
        let restored: ToolPermissionConfig =
            toml::from_str(&serialised).expect("deserialise failed");
        assert_eq!(original, restored);
    }

    #[test]
    fn tool_permission_config_custom_deny_round_trips_toml() {
        let original = ToolPermissionConfig {
            allow: vec!["*".into()],
            deny: vec!["shell_exec".into(), "file_write".into()],
            bundles: Default::default(),
            require_approval: vec![],
        };
        let serialised = toml::to_string(&original).expect("serialise failed");
        let restored: ToolPermissionConfig =
            toml::from_str(&serialised).expect("deserialise failed");
        assert_eq!(original, restored);
    }

    #[test]
    fn tool_permission_config_custom_allow_and_bundles_round_trips_toml() {
        let mut bundles = std::collections::BTreeMap::new();
        bundles.insert(
            "read_only".to_string(),
            vec!["file_read".into(), "web_search".into()],
        );
        bundles.insert("write".to_string(), vec!["file_write".into()]);

        let original = ToolPermissionConfig {
            allow: vec!["file_read".into(), "web_search".into()],
            deny: vec![],
            bundles,
            require_approval: vec![],
        };
        let serialised = toml::to_string(&original).expect("serialise failed");
        let restored: ToolPermissionConfig =
            toml::from_str(&serialised).expect("deserialise failed");
        assert_eq!(original, restored);
    }

    #[test]
    fn tool_config_with_permissions_serialises_correctly() {
        let mut bundles = std::collections::BTreeMap::new();
        bundles.insert("safe".to_string(), vec!["echo".into()]);

        let original = ToolConfig {
            max_identical_failures: 3,
            shell_timeout_secs: 60,
            python_execute: PythonExecuteToolConfig::default(),
            max_output_bytes: 50_000,
            recent_result_images: Some(1),
            search: None,
            browser: BrowserToolConfig::default(),
            permissions: ToolPermissionConfig {
                allow: vec!["echo".into()],
                deny: vec!["shell_exec".into()],
                bundles,
                require_approval: vec![],
            },
        };
        let serialised = toml::to_string(&original).expect("serialise failed");
        let restored: ToolConfig = toml::from_str(&serialised).expect("deserialise failed");
        assert_eq!(original, restored);
    }

    #[test]
    fn tool_config_defaults_include_permissions() {
        let cfg = ToolConfig::default();
        assert_eq!(cfg.permissions.allow, vec!["*".to_string()]);
        assert!(cfg.permissions.deny.is_empty());
        assert!(cfg.permissions.bundles.contains_key("browsing"));
        assert!(cfg.permissions.bundles.contains_key("browser_actions"));
    }

    // --- OutputConfig tests ---

    #[test]
    fn output_config_default_schema_is_none() {
        let cfg = OutputConfig::default();
        assert!(cfg.schema.is_none());
    }

    #[test]
    fn output_config_default_max_retries_is_three() {
        let cfg = OutputConfig::default();
        assert_eq!(cfg.max_retries, 3);
    }

    #[test]
    fn output_config_toml_round_trip_defaults() {
        let original = OutputConfig::default();
        let serialised = toml::to_string(&original).expect("serialise failed");
        let restored: OutputConfig = toml::from_str(&serialised).expect("deserialise failed");
        assert_eq!(original, restored);
    }

    #[test]
    fn output_config_toml_round_trip_with_schema() {
        let original = OutputConfig {
            schema: Some(
                serde_json::json!({"type": "object", "properties": {"answer": {"type": "string"}}}),
            ),
            max_retries: 5,
        };
        // OutputConfig uses JSON for schema — round-trip through JSON (TOML can't
        // represent arbitrary JSON natively, so we verify JSON serialisation).
        let serialised = serde_json::to_string(&original).expect("serialise failed");
        let restored: OutputConfig = serde_json::from_str(&serialised).expect("deserialise failed");
        assert_eq!(original, restored);
    }

    #[test]
    fn resolved_config_output_defaults() {
        let cfg = ResolvedConfig::default();
        assert_eq!(cfg.output.max_retries, 3);
        assert!(cfg.output.schema.is_none());
    }

    // --- require_approval field in ToolPermissionConfig tests ---

    #[test]
    fn tool_permission_config_require_approval_simple_toml_round_trip() {
        let original = ToolPermissionConfig {
            allow: vec!["*".into()],
            deny: vec![],
            bundles: Default::default(),
            require_approval: vec![RequireApprovalEntry::Simple("write_file".to_string())],
        };
        let serialised = toml::to_string(&original).expect("serialise failed");
        let restored: ToolPermissionConfig =
            toml::from_str(&serialised).expect("deserialise failed");
        assert_eq!(original, restored);
        assert_eq!(restored.require_approval[0].tool_name(), "write_file");
    }

    #[test]
    fn tool_permission_config_require_approval_with_options_json_round_trip() {
        // Use JSON since untagged object variant is awkward in TOML inline tables
        let original = ToolPermissionConfig {
            allow: vec!["*".into()],
            deny: vec![],
            bundles: Default::default(),
            require_approval: vec![RequireApprovalEntry::WithOptions(RequireApprovalOptions {
                tool: "execute_command".to_string(),
                timeout: Some(600),
                timeout_policy: Some(ApprovalTimeoutPolicy::Interrupt),
            })],
        };
        let json = serde_json::to_string(&original).expect("serialise failed");
        let restored: ToolPermissionConfig =
            serde_json::from_str(&json).expect("deserialise failed");
        assert_eq!(original, restored);
        assert_eq!(restored.require_approval[0].tool_name(), "execute_command");
    }

    // --- RequireApprovalEntry tests ---

    #[test]
    fn require_approval_entry_simple_tool_name() {
        let entry = RequireApprovalEntry::Simple("write_file".to_string());
        assert_eq!(entry.tool_name(), "write_file");
    }

    #[test]
    fn require_approval_entry_with_options_tool_name() {
        let entry = RequireApprovalEntry::WithOptions(RequireApprovalOptions {
            tool: "execute_command".to_string(),
            timeout: Some(600),
            timeout_policy: Some(ApprovalTimeoutPolicy::Interrupt),
        });
        assert_eq!(entry.tool_name(), "execute_command");
    }

    #[test]
    fn require_approval_entry_simple_deserialises_from_string() {
        let json = r#""write_file""#;
        let entry: RequireApprovalEntry = serde_json::from_str(json).unwrap();
        assert_eq!(entry.tool_name(), "write_file");
    }

    #[test]
    fn require_approval_entry_with_options_deserialises_from_object() {
        let json = r#"{"tool":"execute_command","timeout":600,"timeout_policy":"interrupt"}"#;
        let entry: RequireApprovalEntry = serde_json::from_str(json).unwrap();
        assert_eq!(entry.tool_name(), "execute_command");
        if let RequireApprovalEntry::WithOptions(RequireApprovalOptions {
            timeout,
            timeout_policy,
            ..
        }) = &entry
        {
            assert_eq!(*timeout, Some(600));
            assert_eq!(*timeout_policy, Some(ApprovalTimeoutPolicy::Interrupt));
        } else {
            panic!("expected WithOptions variant");
        }
    }

    #[test]
    fn require_approval_entry_with_options_partial_fields() {
        // timeout and timeout_policy are optional — object with only tool must work
        let json = r#"{"tool":"shell"}"#;
        let entry: RequireApprovalEntry = serde_json::from_str(json).unwrap();
        assert_eq!(entry.tool_name(), "shell");
        if let RequireApprovalEntry::WithOptions(RequireApprovalOptions {
            timeout,
            timeout_policy,
            ..
        }) = entry
        {
            assert!(timeout.is_none());
            assert!(timeout_policy.is_none());
        } else {
            panic!("expected WithOptions variant");
        }
    }

    #[test]
    fn require_approval_entry_json_round_trip_simple() {
        let original = RequireApprovalEntry::Simple("write_file".to_string());
        let json = serde_json::to_string(&original).unwrap();
        let restored: RequireApprovalEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(original, restored);
    }

    #[test]
    fn require_approval_entry_json_round_trip_with_options() {
        let original = RequireApprovalEntry::WithOptions(RequireApprovalOptions {
            tool: "execute_command".to_string(),
            timeout: Some(600),
            timeout_policy: Some(ApprovalTimeoutPolicy::Interrupt),
        });
        let json = serde_json::to_string(&original).unwrap();
        let restored: RequireApprovalEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(original, restored);
    }

    // --- HitlConfig tests ---

    #[test]
    fn a_question_has_no_timer_by_default() {
        let cfg = HitlConfig::default();
        for kind in [
            QuestionKind::ToolCall,
            QuestionKind::Location,
            QuestionKind::Site,
            QuestionKind::Unsandboxed,
        ] {
            assert_eq!(cfg.timer_for(kind), None, "{kind} has a timer");
        }
    }

    #[test]
    fn a_kind_s_timer_takes_what_it_leaves_out_from_every_kind_s() {
        use swage_core::ApprovalTimeoutPolicy;
        let cfg: HitlConfig = toml::from_str(
            r#"
timeout = 60
timeout_policy = "interrupt"

[location]
timeout = 600

[unsandboxed]
timeout_policy = "reject"

["site"]
timeout = 1
timeout_policy = "reject"
"#,
        )
        .unwrap();
        let timer = |kind| cfg.timer_for(kind).map(|t| (t.after.as_secs(), t.policy));
        assert_eq!(
            timer(QuestionKind::Location),
            Some((600, ApprovalTimeoutPolicy::Interrupt))
        );
        assert_eq!(
            timer(QuestionKind::Unsandboxed),
            Some((60, ApprovalTimeoutPolicy::Reject))
        );
        assert_eq!(
            timer(QuestionKind::Site),
            Some((1, ApprovalTimeoutPolicy::Reject))
        );
        assert_eq!(
            timer(QuestionKind::ToolCall),
            Some((60, ApprovalTimeoutPolicy::Interrupt))
        );
    }

    #[test]
    fn hitl_config_default_policy_is_reject() {
        use swage_core::ApprovalTimeoutPolicy;
        let cfg = HitlConfig::default();
        assert_eq!(cfg.timeout_policy, ApprovalTimeoutPolicy::Reject);
    }

    #[test]
    fn hitl_config_toml_round_trip_defaults() {
        let original = HitlConfig::default();
        let serialised = toml::to_string(&original).expect("serialise failed");
        let restored: HitlConfig = toml::from_str(&serialised).expect("deserialise failed");
        assert_eq!(original, restored);
    }

    #[test]
    fn hitl_config_toml_round_trip_with_interrupt_policy() {
        use swage_core::ApprovalTimeoutPolicy;
        let original = HitlConfig {
            timeout: Some(60),
            timeout_policy: ApprovalTimeoutPolicy::Interrupt,
            location: Some(QuestionTimerConfig {
                timeout: Some(600),
                timeout_policy: None,
            }),
            ..Default::default()
        };
        let serialised = toml::to_string(&original).expect("serialise failed");
        let restored: HitlConfig = toml::from_str(&serialised).expect("deserialise failed");
        assert_eq!(original, restored);
    }

    #[test]
    fn resolved_config_default_includes_hitl_defaults() {
        let cfg = ResolvedConfig::default();
        assert_eq!(
            cfg.runtime.hitl.timeout, None,
            "a question has no timer by default"
        );
        assert_eq!(
            cfg.runtime.hitl.timeout_policy,
            ApprovalTimeoutPolicy::Reject,
            "default HITL timeout policy should be Reject",
        );
    }

    #[test]
    fn pricing_config_toml_round_trip() {
        let mut models = std::collections::HashMap::new();
        models.insert(
            "my-model".to_string(),
            ModelPricing {
                input_price_per_mtok: 100,
                output_price_per_mtok: 200,
                ..Default::default()
            },
        );
        let original = PricingConfig { models };
        let serialised = toml::to_string(&original).expect("serialise failed");
        let restored: PricingConfig = toml::from_str(&serialised).expect("deserialise failed");
        assert_eq!(restored.models["my-model"].input_price_per_mtok, 100,);
        assert_eq!(restored.models["my-model"].output_price_per_mtok, 200,);
    }
}
