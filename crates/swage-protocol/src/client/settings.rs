//! Gateway settings, provider discovery, and restart HTTP contracts.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

/// Reasoning effort as the user means it: one provider-neutral intent,
/// ordered lowest to highest, resolved per model against that model's
/// declared [`EffortCapability`] before anything reaches a provider.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema, TS,
)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    /// No reasoning at all — a true disable where the model has one.
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    /// Every level, lowest first.
    pub const ALL: [Effort; 7] = [
        Effort::Off,
        Effort::Minimal,
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::Xhigh,
        Effort::Max,
    ];

    /// The level that spells "on" for a model whose control only switches
    /// reasoning ([`EffortCapability::Switch`]). The vocabulary has no word
    /// for "on": `off` switches such a model off and every other level
    /// switches it on, so whatever has only "on" to record — a menu's On
    /// choice, a listing that says reasoning starts on — writes this level.
    /// It is the middle of the order, so that a setting kept after the
    /// model gains named levels asks them for a middling depth.
    pub const SWITCH_ON: Effort = Effort::Medium;

    /// The wire spelling, which is also the vocabulary users see.
    pub const fn as_str(self) -> &'static str {
        match self {
            Effort::Off => "off",
            Effort::Minimal => "minimal",
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
        }
    }
}

impl std::fmt::Display for Effort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a model's provider actually accepts as an effort control, declared
/// per model in the catalogue or supplied by the provider adapter for the
/// models it serves. The declaration is bound to the provider's documented
/// control: it must admit every level the control accepts and must not
/// collapse levels the control distinguishes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "control", rename_all = "snake_case")]
#[ts(optional_fields = nullable)]
pub enum EffortCapability {
    /// The control takes a named level from a fixed set. `can_disable`
    /// says whether the model can switch reasoning off entirely.
    Levels {
        /// The levels the control accepts, in any order; never `off`,
        /// which is expressed through `can_disable`.
        levels: Vec<Effort>,
        can_disable: bool,
    },
    /// The control takes only a numeric thinking budget, in tokens.
    Budget {
        min_tokens: u32,
        max_tokens: u32,
        can_disable: bool,
    },
    /// The control only switches reasoning on or off: the model takes no
    /// level, so every level but `off` switches it on at the model's own
    /// depth, and `off` switches it off.
    Switch,
    /// Only an explicit request to disable reasoning is sent.
    OffOnly,
    /// The model has no effort control; every intent is omitted.
    None,
}

impl EffortCapability {
    /// The levels a model serves as asked, lowest first: a level outside the
    /// list is clamped or omitted, and an empty list means the model takes no
    /// effort setting at all. `off` is in the list where the model can switch
    /// reasoning off. The effort resolver never clamps other levels to it.
    pub fn levels_served_as_asked(&self) -> Vec<Effort> {
        let (mut levels, can_disable) = match self {
            Self::None => return Vec::new(),
            // Only `off` reaches a switch as asked. Any other level turns
            // reasoning on at the model's own depth, which is none of the
            // named levels.
            Self::Switch | Self::OffOnly => return vec![Effort::Off],
            Self::Levels {
                levels,
                can_disable,
            } => (
                levels
                    .iter()
                    .copied()
                    .filter(|level| *level != Effort::Off)
                    .collect::<Vec<_>>(),
                *can_disable,
            ),
            // A budget expresses every level as a distinct token count.
            Self::Budget { can_disable, .. } => (
                Effort::ALL
                    .into_iter()
                    .filter(|level| *level != Effort::Off)
                    .collect(),
                *can_disable,
            ),
        };
        if can_disable {
            levels.push(Effort::Off);
        }
        levels.sort();
        levels.dedup();
        levels
    }

    /// What this control offers someone choosing an effort for the model.
    pub fn choices(&self) -> EffortChoices {
        match self {
            // `off` is the one level a switch serves as asked.
            Self::Switch => EffortChoices {
                levels: self.levels_served_as_asked(),
                switch_on: Some(Effort::SWITCH_ON),
                listed_default: None,
                served_default: None,
                change_costs_cache: false,
            },
            Self::Levels { .. } | Self::Budget { .. } | Self::OffOnly | Self::None => {
                EffortChoices {
                    levels: self.levels_served_as_asked(),
                    switch_on: None,
                    listed_default: None,
                    served_default: None,
                    change_costs_cache: false,
                }
            }
        }
    }

    /// A declaration that could not be honoured as written, named so the
    /// catalogue can refuse it at load rather than resolve nonsense.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            EffortCapability::Levels { levels, .. } => {
                if levels.is_empty() {
                    return Err("an effort capability with named levels needs at least one".into());
                }
                if levels.contains(&Effort::Off) {
                    return Err(
                        "`off` is not a level; declare it through can_disable instead".into(),
                    );
                }
                let mut seen = std::collections::BTreeSet::new();
                for level in levels {
                    if !seen.insert(*level) {
                        return Err(format!("effort level `{level}` is declared twice"));
                    }
                }
                Ok(())
            }
            EffortCapability::Budget {
                min_tokens,
                max_tokens,
                ..
            } => {
                if min_tokens > max_tokens {
                    return Err(format!(
                        "effort budget range is inverted: min {min_tokens} exceeds max {max_tokens}"
                    ));
                }
                Ok(())
            }
            EffortCapability::Switch | EffortCapability::OffOnly | EffortCapability::None => Ok(()),
        }
    }
}

/// What a model's effort control offers someone choosing an effort for it.
/// A choice is always an [`Effort`]: a model whose reasoning only switches
/// on or off gets no word of its own, and is told apart by `switch_on`.
/// Whatever offers a model's effort, describes it, or checks a level
/// against it reads these choices and not the capability behind them, so
/// that a switch is offered the same way wherever it is met.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct EffortChoices {
    /// The levels the model is served at as asked, lowest first, `off`
    /// among them where its reasoning can be switched off. With
    /// `switch_on` unset, other levels clamp to a supported reasoning
    /// level or are omitted if the list is empty or contains only `off`.
    pub levels: Vec<Effort>,
    /// Set where the model takes no level and its reasoning only switches
    /// on or off: the level to write for "on" ([`Effort::SWITCH_ON`]).
    /// `levels` is then `off` alone. Every other level switches the
    /// model's reasoning on at a depth the model chooses, so a level read
    /// back means "on" unless it is `off`, and is shown as the level that
    /// was asked for wherever a level must be shown: no level is served.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub switch_on: Option<Effort>,
    /// The default effort the model's listing gives, where a turn on the
    /// model takes it when nothing else names one. Unset where the listing
    /// gives none, or gives a reasoning switch's on or off that the control
    /// serving the model does not take; a reader of the listing's own value
    /// would otherwise show a level the listing never named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub listed_default: Option<Effort>,
    /// The effort a turn on the model is served where neither its caller
    /// nor its session names one: the model's own default, else its
    /// listing's, as the model takes it. A level the model lacks is given
    /// as the level it is clamped to, and a reasoning switch's as the level
    /// asked, which reads as on unless it is `off`. Unset where no source
    /// gives a default or no request carries one, and the model then
    /// reasons as its provider has it reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub served_default: Option<Effort>,
    /// Whether a request at another effort than the conversation's last
    /// one loses the provider's prompt cache, so that the next request
    /// pays for the whole context again
    /// ([`ModelCapabilitiesConfig::effort_change_costs_cache`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, as = "Option<_>")]
    pub change_costs_cache: bool,
}

impl EffortChoices {
    /// Whether a request asking for `level` gets what it asked for: that
    /// level, or, where reasoning only switches, on or off as the level
    /// says. A level this refuses is clamped to another, or sent as
    /// nothing where the model takes no effort setting.
    pub fn serves(&self, level: Effort) -> bool {
        self.switch_on.is_some() || self.levels.contains(&level)
    }
}

/// Where a request puts a model's effort: the field its level goes in and
/// the field that switches its reasoning on or off. A model that names
/// neither takes its level in its adapter's own field (`reasoning_effort`
/// on Chat Completions) and is switched off through that field's `none`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct EffortParameters {
    /// The field the level's name is sent in; absent, the adapter's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub level: Option<RequestParameter>,
    /// The field sent `true` when reasoning is on and `false` when it is
    /// off; absent, `off` is sent as a level, and reasoning is switched on
    /// only by an endpoint's own switch (OpenRouter's `reasoning.enabled`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub switch: Option<RequestParameter>,
    /// With no switch, the name the level's field is sent to switch
    /// reasoning off, as the model's listing spells it; absent, `none`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub off_level: Option<String>,
}

/// One field of a request body, named by its key and where it sits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct RequestParameter {
    pub key: String,
    pub placement: ParameterPlacement,
}

/// Where a request field sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum ParameterPlacement {
    /// At the top level of the request body.
    Body,
    /// Inside the body's `chat_template_kwargs` object, which a server
    /// running an open model's chat template passes to the template.
    ChatTemplateKwargs,
}

impl RequestParameter {
    /// A key that is empty, or that would overwrite a field the adapter
    /// already writes at the top level, cannot be honoured.
    pub fn validate(&self) -> Result<(), String> {
        const ADAPTER_FIELDS: &[&str] = &[
            "model",
            "messages",
            "max_tokens",
            "temperature",
            "stop",
            "stream",
            "stream_options",
            "tools",
            "tool_choice",
            "chat_template_kwargs",
        ];
        if self.key.trim().is_empty() {
            return Err("a request field needs a key".into());
        }
        if self.placement == ParameterPlacement::Body && ADAPTER_FIELDS.contains(&self.key.as_str())
        {
            return Err(format!(
                "`{}` is a field the request already carries for itself",
                self.key
            ));
        }
        Ok(())
    }
}

impl EffortParameters {
    /// The name the level's field is sent to switch reasoning off.
    pub fn off_level(&self) -> &str {
        self.off_level.as_deref().unwrap_or("none")
    }

    /// The field the level goes in: the one the model names, else Chat
    /// Completions' own `reasoning_effort`.
    pub fn level_field(&self) -> RequestParameter {
        self.level.clone().unwrap_or_else(|| RequestParameter {
            key: "reasoning_effort".to_owned(),
            placement: ParameterPlacement::Body,
        })
    }

    /// Each field must be one a request can carry, and the switch must not
    /// be the field the level goes in, named or not, since writing one
    /// would overwrite the other.
    pub fn validate(&self) -> Result<(), String> {
        for parameter in self.level.iter().chain(&self.switch) {
            parameter.validate()?;
        }
        if self
            .off_level
            .as_deref()
            .is_some_and(|name| name.trim().is_empty())
        {
            return Err("the level that switches reasoning off needs a name".into());
        }
        if self
            .switch
            .as_ref()
            .is_some_and(|switch| *switch == self.level_field())
        {
            return Err("the level and the switch need fields of their own".into());
        }
        Ok(())
    }
}

/// What a provider's model listing declares about one model. Each value is
/// unset where the listing says nothing of it; a value the model's own
/// settings give overrides the listing's, and a value neither gives takes
/// the default for its provider's protocol.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ListedCapabilities {
    /// The name the listing shows the model under.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub name: Option<String>,
    /// The most tokens of context the model takes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub context_window: Option<u32>,
    /// The most output tokens one response may carry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub output_limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub reads_images: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub supports_tools: Option<bool>,
    /// Whether the model can make several tool calls in a reply when allowed.
    /// This declaration does not grant permission to make them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub several_tool_calls: Option<bool>,
    /// The model's reasoning control: its levels and whether it can be
    /// switched off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub effort: Option<EffortCapability>,
    /// The level the model reasons at when a request names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub default_effort: Option<Effort>,
    /// Where a request puts the level and the on/off switch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub effort_parameters: Option<EffortParameters>,
    /// How far the model's earlier reasoning is sent back to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub reasoning_replay: Option<ReasoningReplay>,
    /// Whether the model reasons at all. One that does not takes no
    /// reasoning a plugin's step supplies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub reasons: Option<bool>,
    /// Whether the model answers chat. An embedding, speech-recognition or
    /// other model a conversation cannot run on does not, and is not
    /// offered on its listing's word alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub answers_chat: Option<bool>,
    /// Whether a request at another effort than the one before it loses
    /// the provider's prompt cache
    /// ([`ModelCapabilitiesConfig::effort_change_costs_cache`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub effort_change_costs_cache: Option<bool>,
}

impl ListedCapabilities {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Fill each value this listing leaves unset from `other`.
    pub fn fill_from(&mut self, other: Self) {
        let Self {
            name,
            context_window,
            output_limit,
            reads_images,
            supports_tools,
            several_tool_calls,
            effort,
            default_effort,
            effort_parameters,
            reasoning_replay,
            reasons,
            answers_chat,
            effort_change_costs_cache,
        } = other;
        self.name = self.name.take().or(name);
        self.context_window = self.context_window.or(context_window);
        self.output_limit = self.output_limit.or(output_limit);
        self.reads_images = self.reads_images.or(reads_images);
        self.supports_tools = self.supports_tools.or(supports_tools);
        self.several_tool_calls = self.several_tool_calls.or(several_tool_calls);
        self.effort = self.effort.take().or(effort);
        self.default_effort = self.default_effort.or(default_effort);
        self.effort_parameters = self.effort_parameters.take().or(effort_parameters);
        self.reasoning_replay = self.reasoning_replay.or(reasoning_replay);
        self.reasons = self.reasons.or(reasons);
        self.answers_chat = self.answers_chat.or(answers_chat);
        self.effort_change_costs_cache =
            self.effort_change_costs_cache.or(effort_change_costs_cache);
    }

    /// The listing as Swage can honour it: an effort control or request
    /// field that could not be honoured as written is left unset, as a
    /// default level the effort control does not serve.
    pub fn validated(mut self) -> Self {
        if self
            .effort
            .as_ref()
            .is_some_and(|effort| effort.validate().is_err())
        {
            self.effort = None;
        }
        if self
            .effort_parameters
            .as_ref()
            .is_some_and(|parameters| parameters.validate().is_err())
        {
            self.effort_parameters = None;
        }
        if let (Some(level), Some(effort)) = (self.default_effort, &self.effort)
            && !effort.choices().serves(level)
        {
            self.default_effort = None;
        }
        self
    }
}

/// Where the value a model is served with comes from. The first of these
/// to give a value decides it: a person's own answer wins over anything
/// Swage found, a listing's statement over a check, and a check over what
/// is known of the protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum CapabilitySource {
    /// The model's own settings: what a person, or an agent they allow,
    /// set for it.
    Model,
    /// The provider's own settings: what a person set for every model it
    /// serves.
    Provider,
    /// What the provider's model listing declares.
    Listing,
    /// What a check of the model on its provider found
    /// ([`CheckedCapabilities`]).
    Check,
    /// What Swage knows of the provider's protocol, where none of the
    /// others says.
    ProtocolDefault,
    /// Not known: a check of the model ran and could not tell, and nothing
    /// above it says. The value beside this source is the one Swage acts
    /// on meanwhile, which is the protocol's; it is not a finding, and is
    /// shown as not known.
    NotKnown,
}

/// What a check of a model on its provider found for one answer, and when.
///
/// The schema names each kind of answer's own type (`Checked_boolean`), so
/// that a second kind of answer takes a name of its own beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[schemars(rename = "Checked_{T}")]
#[ts(optional_fields = nullable)]
pub struct Checked<T> {
    /// What the check found. Unset where the check ran and could not tell:
    /// the answer is then held as not known, and no guess is kept in its
    /// place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub answer: Option<T>,
    /// Whether the answer is unset because the check's requests failed,
    /// rather than because what came back could not tell. A failure is
    /// usually passing, so the model is asked again later.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, as = "Option<_>")]
    pub failed: bool,
    pub checked_at: DateTime<Utc>,
}

impl<T: Copy> Checked<T> {
    /// `newer` over `held`: a check not made leaves what is held, and one
    /// whose requests failed takes no found answer away.
    pub fn newest(held: Option<Self>, newer: Option<Self>) -> Option<Self> {
        match (held, newer) {
            (held, None) => held,
            (Some(held), Some(newer)) if newer.failed && held.answer.is_some() => Some(held),
            (_, newer) => newer,
        }
    }
}

/// Which of OpenAI's two APIs an endpoint is spoken to in. OpenAI's own
/// endpoint answers both, and an endpoint compatible with OpenAI's may
/// answer either alone, or one for some of its models and the other for the
/// rest.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiApi {
    /// `POST /chat/completions`.
    #[default]
    ChatCompletions,
    /// `POST /responses`.
    Responses,
}

/// What checks of one model on its provider found: requests Swage sent the
/// model to see what it does, where neither a person nor the provider's
/// listing says. Each answer is unset until a check has asked for it, and
/// keeps what the last check to ask found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct CheckedCapabilities {
    /// Which of OpenAI's APIs answered for the model, on a provider that
    /// speaks one of them ([`OpenAiApi`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub api: Option<Checked<OpenAiApi>>,
    /// The API the other answers here were asked over, on such a provider.
    /// They say nothing of the model over the other one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub asked_over: Option<OpenAiApi>,
    /// The upstream providers a relay named as answering, where the
    /// answers here were found through them. Where there are several, an
    /// answer is one they all gave.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub through: Vec<String>,
    /// Whether the model is given reasoning written elsewhere and supplied
    /// with a reply ([`ModelCapabilitiesConfig::accepts_supplied_reasoning`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub accepts_supplied_reasoning: Option<Checked<bool>>,
    /// Whether the provider drops reasoning from replies before the latest
    /// user message ([`ModelCapabilitiesConfig::drops_earlier_reasoning`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub drops_earlier_reasoning: Option<Checked<bool>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub reads_images: Option<Checked<bool>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub supports_tools: Option<Checked<bool>>,
    /// Whether the model makes several tool calls in one reply when it is
    /// let. A turn asks for one at a time whatever this says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub several_tool_calls: Option<Checked<bool>>,
}

impl CheckedCapabilities {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// These findings with only what holds over `api`: every answer asked
    /// over the other API is left out.
    #[must_use]
    pub fn holding_over(self, api: Option<OpenAiApi>) -> Self {
        if self.asked_over == api {
            return self;
        }
        Self {
            api: self.api,
            ..Self::default()
        }
    }

    /// What findings made through several upstream providers say together:
    /// each answer they all gave. One they differ on, or that some of them
    /// could not give or were not asked for, is not known. One no upstream
    /// was asked is unset.
    #[must_use]
    pub fn agreed<'a>(upstreams: impl IntoIterator<Item = (&'a String, &'a Self)>) -> Self {
        fn both<T: Copy + PartialEq>(
            one: Option<Checked<T>>,
            other: Option<Checked<T>>,
        ) -> Option<Checked<T>> {
            let (Some(one), Some(other)) = (one, other) else {
                return one.or(other).map(|asked| Checked {
                    answer: None,
                    ..asked
                });
            };
            Some(Checked {
                answer: one.answer.filter(|answer| other.answer == Some(*answer)),
                failed: one.failed || other.failed,
                checked_at: one.checked_at.max(other.checked_at),
            })
        }
        upstreams
            .into_iter()
            .map(|(name, found)| Self {
                through: vec![name.clone()],
                ..found.clone()
            })
            .reduce(|one, other| Self {
                api: both(one.api, other.api),
                asked_over: one.asked_over.or(other.asked_over),
                through: [one.through, other.through].concat(),
                accepts_supplied_reasoning: both(
                    one.accepts_supplied_reasoning,
                    other.accepts_supplied_reasoning,
                ),
                drops_earlier_reasoning: both(
                    one.drops_earlier_reasoning,
                    other.drops_earlier_reasoning,
                ),
                reads_images: both(one.reads_images, other.reads_images),
                supports_tools: both(one.supports_tools, other.supports_tools),
                several_tool_calls: both(one.several_tool_calls, other.several_tool_calls),
            })
            .unwrap_or_default()
    }

    /// Take every answer `newer` asked for in place of the one held. An
    /// answer it did not ask for stays as it was, and so does a found
    /// answer where asking again failed; but answers asked over another
    /// API than `newer`'s go, since they say nothing over this one.
    pub fn take_from(&mut self, newer: Self) {
        if newer.asked_over.is_some() {
            *self = std::mem::take(self).holding_over(newer.asked_over);
        }
        let Self {
            api,
            asked_over,
            through,
            accepts_supplied_reasoning,
            drops_earlier_reasoning,
            reads_images,
            supports_tools,
            several_tool_calls,
        } = newer;
        self.api = Checked::newest(self.api, api);
        self.asked_over = asked_over.or(self.asked_over);
        if !through.is_empty() {
            self.through = through;
        }
        self.accepts_supplied_reasoning =
            Checked::newest(self.accepts_supplied_reasoning, accepts_supplied_reasoning);
        self.drops_earlier_reasoning =
            Checked::newest(self.drops_earlier_reasoning, drops_earlier_reasoning);
        self.reads_images = Checked::newest(self.reads_images, reads_images);
        self.supports_tools = Checked::newest(self.supports_tools, supports_tools);
        self.several_tool_calls = Checked::newest(self.several_tool_calls, several_tool_calls);
    }
}

/// One answer about a model as things stand, with where it comes from and
/// why it is so. Most answers are yes or no; one that is not, such as
/// which levels of effort a model takes, carries its own type the same
/// way, so every answer is read with its source in one shape.
///
/// The schema names each kind of answer's own type (`ModelAnswer_boolean`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[schemars(rename = "ModelAnswer_{T}")]
pub struct ModelAnswer<T = bool> {
    /// The answer Swage acts on. Where `source` is `not_known` it is what
    /// Swage does until a check can tell, and not something it found.
    pub answer: T,
    pub source: CapabilitySource,
    /// Why, in a sentence that may be shown to a person: which source
    /// decided, and for the protocol's answer what that rests on.
    pub why: String,
}

/// What a model on its provider does, each answer as every reader of it
/// takes it: a turn, the provider's adapter, a plugin and the Settings
/// page read these and never weigh the sources for themselves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ModelAnswers {
    /// Which of OpenAI's APIs the model is spoken to in; unset on a
    /// provider that speaks neither.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub api: Option<ModelAnswer<OpenAiApi>>,
    /// Whether the model is given reasoning a plugin's step supplies with
    /// a reply.
    pub accepts_supplied_reasoning: ModelAnswer,
    /// Whether the provider drops reasoning from replies before the latest
    /// user message, so that the model no longer sees it.
    pub drops_earlier_reasoning: ModelAnswer,
    pub reads_images: ModelAnswer,
    pub supports_tools: ModelAnswer,
    /// The effort control a request can carry, where known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub effort: Option<ModelAnswer<EffortCapability>>,
    pub effort_change_costs_cache: ModelAnswer,
    /// Whether the model can make several tool calls when allowed, where known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub several_tool_calls: Option<ModelAnswer>,
}

/// What a provider does with a request that would carry its credential over
/// plain `http://` to an address that is not loopback: refuse every request,
/// send after one recorded warning, or send silently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
pub enum PlaintextCredentialPolicy {
    Refuse,
    Warn,
    Allow,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
pub enum ProviderProtocol {
    /// OpenAI, or an endpoint compatible with it. Which of OpenAI's APIs
    /// each model is spoken to in is the provider's `api` where a person
    /// set it, and is otherwise found by asking.
    OpenAi,
    /// OpenAI, or an endpoint compatible with it, always spoken to in the
    /// Responses API: how a provider was given that API before `api`.
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    Anthropic,
    Google,
    OpenRouter,
    Codex,
    /// Google's Antigravity CLI installed beside the gateway, on the sign-in
    /// it holds itself.
    Antigravity,
    /// Anthropic's Claude Code installed beside the gateway, on the Claude
    /// subscription it is signed in to itself.
    #[serde(rename = "claude-subscription")]
    ClaudeSubscription,
    /// An endpoint an installed plugin's provider adapter speaks for.
    Plugin,
}

impl ProviderProtocol {
    /// Where a key goes when the provider has no explicit Base URL.
    /// Installed programs and plugin adapters have no default address.
    pub fn default_base_url(&self) -> &'static str {
        match self {
            Self::OpenAi | Self::OpenAiResponses => "https://api.openai.com/v1",
            Self::Anthropic => "https://api.anthropic.com",
            Self::Google => "https://generativelanguage.googleapis.com",
            Self::OpenRouter => "https://openrouter.ai/api/v1",
            Self::Codex | Self::Antigravity | Self::ClaudeSubscription | Self::Plugin => "",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ProviderSettings {
    #[serde(default)]
    #[ts(optional = nullable)]
    pub display_name: Option<String>,
    pub protocol: ProviderProtocol,
    /// Which of OpenAI's APIs every model on the provider is spoken to in,
    /// where a person set it; unset, each model is asked. Only for the
    /// `openai` protocol.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub api: Option<OpenAiApi>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub worker_staleness_threshold_ms: Option<u64>,
    pub base_url: Option<String>,
    pub api_key_secret_ref: Option<String>,
    pub api_key_env: Option<String>,
    pub has_credential: bool,
    /// When the stored key last changed, so a page can recognise a
    /// replacement even when the reference stayed the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub key_updated_at: Option<String>,
    pub command: Option<String>,
    /// A plugin adapter addressed as `providers.<function>` or `<plugin>/<provider>`.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub adapter: Option<String>,
    pub state_dir: Option<PathBuf>,
    /// Whether an installed program may work on whatever it is set up with,
    /// such as a gateway or an API key, and not only on the person's plan.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub program_setup: bool,
    /// The provider's plaintext-credential policy; `warn` when unset.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub plaintext_credentials: Option<PlaintextCredentialPolicy>,
}

/// How Chat Completions carries the instructions for a model on this provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum InstructionLayout {
    /// Send separate system messages unless the server refuses them.
    #[default]
    Auto,
    /// Combine the instructions in one system message.
    SingleSystem,
    /// Put the instructions before the conversation in a user message.
    InUserMessage,
}

impl InstructionLayout {
    pub fn is_auto(&self) -> bool {
        *self == Self::Auto
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct SaveProviderSettings {
    #[serde(default)]
    #[ts(optional = nullable)]
    pub display_name: Option<String>,
    pub protocol: ProviderProtocol,
    /// Which of OpenAI's APIs every model on the provider is spoken to in,
    /// where a person set it; unset, each model is asked. Only for the
    /// `openai` protocol.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub api: Option<OpenAiApi>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub worker_staleness_threshold_ms: Option<u64>,
    pub base_url: Option<String>,
    pub api_key_secret_ref: Option<String>,
    pub api_key_env: Option<String>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub api_key: Option<String>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub command: Option<String>,
    /// A plugin adapter addressed as `providers.<function>` or `<plugin>/<provider>`.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub adapter: Option<String>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub state_dir: Option<PathBuf>,
    /// Whether an installed program may work on whatever it is set up with,
    /// such as a gateway or an API key, and not only on the person's plan;
    /// left out, the running value stands (`false` for a new provider).
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub program_setup: Option<bool>,
    /// The provider's plaintext-credential policy; left out, the running
    /// value stands (`warn` for a new provider).
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub plaintext_credentials: Option<PlaintextCredentialPolicy>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct ModelCapabilitiesConfig {
    /// The layout chosen for Chat Completions. Omitted for automatic handling.
    #[serde(default, skip_serializing_if = "InstructionLayout::is_auto")]
    #[ts(optional, as = "Option<_>")]
    pub instruction_layout: InstructionLayout,
    /// Whether the model's earlier reasoning is sent back to it, and how far;
    /// absent, the provider's default applies (see [`ReasoningReplay`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub reasoning_replay: Option<ReasoningReplay>,
    /// The model's effort control, when the catalogue declares one; absent,
    /// the provider adapter's declaration for the models it serves applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub effort: Option<EffortCapability>,
    /// The most output tokens one response may carry, when the catalogue
    /// declares it; absent, the provider adapter's account for the models it
    /// serves applies, and a model neither declares takes the adapter's
    /// floor. A caller's own `max_tokens` is sent as it is either way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub output_limit: Option<u32>,
    /// Whether the model takes reasoning a plugin's step supplies on an
    /// assistant message, sent in its provider's own form; absent, the
    /// default for the provider's protocol applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub accepts_supplied_reasoning: Option<bool>,
    /// Whether the provider drops reasoning from replies before the latest
    /// user message, so that the model no longer sees it; absent, the
    /// default for the provider's protocol applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub drops_earlier_reasoning: Option<bool>,
    /// Whether the model reads images: those a person attaches, and those a
    /// tool returns with its result. Absent, the default for the provider's
    /// protocol applies, which is whether its adapter can carry images at
    /// all; a model cannot be set to read images over an adapter that
    /// cannot carry them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub reads_images: Option<bool>,
    /// Whether the model takes tools. A model that takes none is offered
    /// no tools, and its turns run without them. Absent, what the
    /// provider's model listing declares applies, else yes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub supports_tools: Option<bool>,
    /// Whether the model can make several tool calls in a reply when allowed.
    /// This declaration does not grant permission to make them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub several_tool_calls: Option<bool>,
    /// Where a request puts the model's effort level and its on/off
    /// switch; absent, what the provider's model listing declares applies,
    /// else the adapter's own field. Only Chat Completions adapters (the
    /// `openai` and `openrouter` protocols) carry these.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub effort_parameters: Option<EffortParameters>,
    /// Whether requests ask the model for short replies, in the form its
    /// provider's API takes that preference (OpenAI's low verbosity);
    /// absent, what is known of the model on its provider's endpoint
    /// applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub short_replies: Option<bool>,
    /// Whether a request at another effort than the one before it loses
    /// the provider's prompt cache, so that the next request pays for the
    /// whole context again; absent, the default for the provider's
    /// protocol applies. A person changing a conversation's effort is
    /// warned first where it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub effort_change_costs_cache: Option<bool>,
}
impl ModelCapabilitiesConfig {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// How much of a model's earlier reasoning is sent back to it, in its
/// provider's own form: signed thinking blocks on Anthropic Messages,
/// reasoning items on OpenAI Responses, thought signatures on Gemini, and the
/// reasoning fields a Chat Completions provider returned, in the fields it
/// returned them in. Reasoning goes back only to the model on the provider
/// that produced it.
///
/// A model that sets none takes its provider's default: `every_request`
/// wherever Swage knows the form the provider takes reasoning in, and `off`
/// where it does not, as for Codex or a provider a plugin serves. On OpenAI
/// Responses a setting other than `off` also asks for the encrypted
/// reasoning that is sent back, which the default asks for only of a model
/// the gateway knows to reason or one with an effort set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningReplay {
    /// Reasoning is never sent back.
    Off,
    /// Sent back only within the turn that produced it: on the requests
    /// that follow its tool results, and not on later turns. For providers
    /// that want earlier turns' reasoning left out.
    ToolRounds,
    /// Sent back after a tool result and on every later turn.
    EveryRequest,
}

impl ReasoningReplay {
    /// The wire spelling, which is also the vocabulary the Settings record
    /// and the `model_provider` tool use.
    pub const fn as_str(self) -> &'static str {
        match self {
            ReasoningReplay::Off => "off",
            ReasoningReplay::ToolRounds => "tool_rounds",
            ReasoningReplay::EveryRequest => "every_request",
        }
    }
}

impl std::fmt::Display for ReasoningReplay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ModelSettings {
    pub provider_id: String,
    pub model_id: String,
    pub aliases: Vec<String>,
    pub context_window: Option<u32>,
    pub generation_preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub default_effort: Option<Effort>,
    /// The model's own settings, each of which overrides what its
    /// provider's model listing declares.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub capabilities: ModelCapabilitiesConfig,
    /// Whether the model is offered wherever a model is chosen. A model
    /// switched off is offered nowhere and keeps everything set on it.
    #[serde(default = "model_offered_by_default")]
    #[ts(optional, as = "Option<_>")]
    pub offered: bool,
    /// What the provider's model listing last declared about the model,
    /// kept so a gateway that cannot reach the listing still knows it.
    /// The gateway reads it from the listing; a save ignores it.
    #[serde(default, skip_serializing_if = "ListedCapabilities::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub listed: ListedCapabilities,
    /// What checks of the model on its provider found, with when each
    /// answer was checked. The gateway reads it from its saved findings; a
    /// save ignores it.
    #[serde(default, skip_serializing_if = "CheckedCapabilities::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub checked: CheckedCapabilities,
    /// What the model does as things stand, each answer with its source.
    /// Unset where the model's provider is not configured, so that there
    /// is no protocol to answer by. The gateway reports it; a save ignores
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub answers: Option<ModelAnswers>,
    /// What stands for each answer with nothing of a person's own set on
    /// the model: what Swage found, and what clearing a person's answer
    /// returns the model to. It differs from `answers` only where
    /// `capabilities` sets the answer. Unset where `answers` is. The
    /// gateway reports it; a save ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub found: Option<ModelAnswers>,
    /// Whether the provider's listing, when last read, did not name the
    /// model. A model the owner set something on, or chose as the default,
    /// stays in the catalogue with what was last listed; one the listing
    /// alone offered leaves it.
    /// The gateway reports it; a save ignores it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, as = "Option<_>")]
    pub missing_from_listing: bool,
    /// Whether the provider's listing alone offers the model, with nothing
    /// set on it of its own. Saved unchanged, such a model is not written
    /// to the configuration, and it leaves the catalogue when the listing
    /// drops it unless it is the owner's default. The gateway reports it; a save ignores it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, as = "Option<_>")]
    pub from_listing: bool,
}

fn model_offered_by_default() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct GenerationPresetConfig {
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub stop_sequences: Vec<String>,
    /// Omission clears metadata. JSON null is a value in its own right.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::settings_section::present_field"
    )]
    #[ts(optional, type = "unknown")]
    pub metadata: Option<serde_json::Value>,
}
impl GenerationPresetConfig {
    pub fn is_empty(&self) -> bool {
        self.max_tokens.is_none()
            && self.temperature.is_none()
            && self.stop_sequences.is_empty()
            && self.metadata.is_none()
    }
}

#[cfg(test)]
mod generation_preset_tests {
    use super::GenerationPresetConfig;
    use serde_json::json;

    #[test]
    fn metadata_omission_and_explicit_null_round_trip_separately() {
        for (wire, expected) in [
            (json!({}), None),
            (json!({"metadata": null}), Some(json!(null))),
        ] {
            let preset: GenerationPresetConfig = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(preset.metadata, expected);
            assert_eq!(
                serde_json::to_value(preset).unwrap().get("metadata"),
                wire.get("metadata")
            );
        }
    }
}

super::settings_section::settings_choice! {
    #[derive(Default)]
    pub enum ApprovalTimeoutPolicy {
        #[default]
        Reject => "reject",
        Interrupt => "interrupt",
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct RequireApprovalOptions {
    pub tool: String,
    #[ts(optional, type = "number | null")]
    pub timeout: Option<u64>,
    pub timeout_policy: Option<ApprovalTimeoutPolicy>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(untagged)]
#[ts(optional_fields = nullable)]
pub enum RequireApprovalEntry {
    Simple(String),
    WithOptions(#[ts(inline)] RequireApprovalOptions),
}
impl RequireApprovalEntry {
    pub fn tool_name(&self) -> &str {
        match self {
            Self::Simple(name) => name,
            Self::WithOptions(options) => &options.tool,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct SandboxConfig {
    pub enabled: bool,
    pub allow_degraded_execution: bool,
    /// What a sandboxed command can reach on the network.
    pub network: SandboxNetwork,
    /// Under the recorded proxy, the hosts a sandboxed command reaches
    /// without the judge being asked: an exact host, or `*.suffix` for a
    /// host and every name beneath it. Any other host goes to the request
    /// judge and fails closed without its yes. Read only when `network` is
    /// `proxy`.
    pub egress_hosts: Vec<String>,
    /// Names of the gateway's environment variables a command started for
    /// an agent is also given, sandboxed or not. Antigravity, Claude Code
    /// and the commands Antigravity runs itself are not given them. Every other variable of the
    /// gateway's own stays out of a command's environment, which carries
    /// only the development settings (path, home, locale, terminal, tool
    /// caches, git configuration), the proxy on the host's network, and
    /// these.
    pub environment_passthrough: Vec<String>,
    /// Local (Unix) sockets a sandboxed command may also connect to, each a
    /// socket or a directory of them, by absolute path or from `~/`. A
    /// command reaches its own servers, those in the folders its turn was
    /// given, the operator's SSH agent and the system's name lookups without
    /// being listed here, and no other. What listens on a socket runs
    /// outside the sandbox: listing Docker's lets a command do anything
    /// Docker can.
    pub local_sockets: Vec<String>,
}

/// What a sandboxed command can reach on the network.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum SandboxNetwork {
    /// The host's network, directly, as an unsandboxed command reaches it.
    #[default]
    Open,
    /// No network at all.
    None,
    /// Only through the gateway's recording proxy: every destination is
    /// recorded, a listed host is reached, and any other host is put to the
    /// request judge.
    Proxy,
}

impl SandboxNetwork {
    /// The one of the two that lets a command reach less.
    pub fn narrower(self, other: Self) -> Self {
        match (self, other) {
            (Self::None, _) | (_, Self::None) => Self::None,
            (Self::Proxy, _) | (_, Self::Proxy) => Self::Proxy,
            (Self::Open, Self::Open) => Self::Open,
        }
    }
}

/// Every turn is sandboxed unless configuration turns it off, running
/// without isolation after a failed sandbox setup needs its own opt-in, and
/// a sandboxed command reaches the network as the host does.
impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            allow_degraded_execution: false,
            network: SandboxNetwork::Open,
            egress_hosts: Vec::new(),
            environment_passthrough: Vec::new(),
            local_sockets: Vec::new(),
        }
    }
}
/// The size past which a turn's context is compacted, counted in messages or
/// in tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum CompactionThresholdConfig {
    Messages(u32),
    Tokens(#[ts(type = "number")] u64),
}

super::settings_section::settings_choice! {
    #[derive(Default)]
    pub enum ContextTransferMode {
        #[default]
        None => "none",
        Explicit => "explicit",
        Summary => "summary",
    }
}
super::settings_section::settings_choice! {
    pub enum ContextTransferField {
        System => "system",
        User => "user",
        Assistant => "assistant",
    }
}

pub use super::runtime_settings::{
    ACCEPTED_SCHEME_PATTERN, AttachmentsConfig, CommunicationConfig, ContextConfig,
    ContextTransferConfig, ContextTransferTargetConfig, HitlConfig, JudgeConfig,
    MAX_ARCHIVE_AFTER_DAYS, MAX_CURATOR_IDLE_MINUTES, MemoryConfig, ModelPricing,
    ObservabilityConfig, PartialAttachmentsConfig, PartialCommunicationConfig,
    PartialContextConfig, PartialContextTransferConfig, PartialContextTransferTargetConfig,
    PartialHitlConfig, PartialJudgeConfig, PartialMemoryConfig, PartialModelPricing,
    PartialObservabilityConfig, PartialPricingConfig, PartialQuestionTimerConfig,
    PartialSessionsConfig, PartialToolConfig, PartialVoiceConfig, PricingConfig,
    QuestionTimerConfig, RuntimeSettings, RuntimeSettingsUpdate, SessionsConfig, ToolConfig,
    ToolConfigUpdate, VoiceConfig,
};
pub use super::runtime_settings::{
    BrowserScreenshotPolicy, BrowserToolConfig, MAX_IDENTICAL_FAILURES, PythonExecuteToolConfig,
    PythonRuntimePolicy, SearchBackend, SearchProviderConfig, ToolPermissionConfig,
    ToolPermissionUpdate,
};

/// Which state of the settings an answer tells. Answers can arrive in
/// another order than the gateway gave them, and one page's tabs share what
/// they keep, so whatever keeps settings it read compares revisions before
/// it lets an answer replace them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct SettingsRevision {
    /// The run of the gateway that answered. Numbers from different runs
    /// have no order between them.
    pub gateway_run: Uuid,
    /// Counts the changes of the settings within that run: of two answers,
    /// the one with the higher number tells the later settings.
    #[ts(type = "number")]
    pub number: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct SettingsResponse {
    pub revision: SettingsRevision,
    pub providers: BTreeMap<String, ProviderSettings>,
    /// How many models each provider's saved listing names as last read,
    /// including those it says answer no chat, which the listing alone
    /// does not offer: one is offered only as the default or by a row the
    /// owner keeps for it. A provider whose listing has not been read from
    /// its endpoint has none.
    pub listed_model_counts: BTreeMap<String, u32>,
    pub default_provider: String,
    pub models: BTreeMap<String, ModelSettings>,
    /// What each catalogue entry offers someone choosing its effort, as the
    /// configured provider serves it.
    pub model_effort_choices: BTreeMap<String, EffortChoices>,
    pub default_model: String,
    /// Whether `default_model` is the one Swage chose from what is offered,
    /// the owner having chosen none. Swage chooses again when what is
    /// offered no longer includes it.
    pub default_model_automatic: bool,
    /// The installation's Light work model, by catalogue key: what work
    /// marked light runs on. Empty where none is chosen, and light work
    /// then runs on the model the same work would run on unmarked.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub light_model: String,
    pub generation_presets: HashMap<String, GenerationPresetConfig>,
    pub sandbox: SandboxConfig,
    #[serde(flatten)]
    pub runtime: RuntimeSettings,
    pub restart_required: bool,
    pub can_restart: bool,
    /// The settings holding a service address an agent set, each named by
    /// its dotted path (`providers.<id>.base_url`, `tools.search.base_url`).
    /// The gateway calls such an address only where it leads to a public
    /// address; a change from the person that names the address makes it
    /// theirs, called wherever it leads.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub agent_set_addresses: Vec<String>,
    /// In the answer to a save that renamed a tool bundle: the topics' and
    /// agents' files, and the definitions, whose tool rules were changed to
    /// the new name, each named for the person. The installation's own rules
    /// are in this document and are not listed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub rules_renamed: Vec<String>,
    /// In the answer to a save: where a deny rule already held the name a
    /// tool bundle now has, and so withholds its tools from here on, each
    /// place named for the person.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub rules_taking_hold: Vec<String>,
    /// What stopped the gateway using a provider when it last tried, by
    /// provider. One it has not tried since it started, or whose last try
    /// met none of these, has none.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub provider_problems: BTreeMap<String, ProviderProblem>,
}

/// Why a provider could not be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProblem {
    /// It refused the key it was sent, or wants one and was sent none.
    KeyRefused,
    /// Its configured key could not be read on the gateway's machine.
    KeyUnavailable,
    /// No connection to its server could be made, or the gateway may not or
    /// cannot send it a request as it is set up.
    NotReached,
}

/// Providers, models, generation presets and defaults the Settings page
/// read before editing.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct ModelCatalogueBaseline {
    /// Stored key change times as read by the page, by provider.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub key_updates: HashMap<String, String>,
    pub default_provider: String,
    pub providers: HashMap<String, SaveProviderSettings>,
    pub default_model: String,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub default_model_automatic: bool,
    /// The Light work model the page read; absent, the page did not read one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub light_model: Option<String>,
    pub models: HashMap<String, ModelSettings>,
    pub generation_presets: HashMap<String, GenerationPresetConfig>,
}

/// A general settings save. The sandbox and approval requirements are saved
/// through the scoped security settings, and the restart flags are the
/// gateway's to report; a save carrying any field not declared here is
/// refused rather than applied in part.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct SaveSettingsRequest {
    pub default_provider: String,
    pub providers: HashMap<String, SaveProviderSettings>,
    pub default_model: String,
    /// Leave the default for Swage to choose from what is offered: it keeps
    /// the default in force while that is offered and chooses another when
    /// not. A `default_model` other than the one in force is the owner's
    /// choice whatever this says; unset, a named `default_model` is the
    /// owner's, the model already in force included.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, as = "Option<_>")]
    pub default_model_automatic: bool,
    /// The Light work model by catalogue key, or empty for none. Absent,
    /// the save leaves the Light work model as it stands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub light_model: Option<String>,
    pub models: HashMap<String, ModelSettings>,
    /// With a baseline, apply only the catalogue fields the caller edited.
    /// Without one, replace the catalogue with the supplied settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub model_baseline: Option<ModelCatalogueBaseline>,

    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub generation_presets: HashMap<String, GenerationPresetConfig>,
    /// The runtime sections as the caller read them before editing. With a
    /// section here, the same section of the save changes only the settings
    /// it holds otherwise than this, and every other setting of the section
    /// stays as the gateway holds it. A section the save names and this
    /// does not is taken whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub runtime_baseline: Option<RuntimeSettingsUpdate>,
    /// The tool bundles this save gives a new name, each old name with the
    /// new one, so that the rules naming them follow; empty where it renames
    /// none. Absent, a bundle that is gone and a new one with exactly its
    /// tools are taken for one bundle renamed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub renamed_bundles: Option<BTreeMap<String, String>>,
    #[serde(flatten)]
    pub runtime: RuntimeSettingsUpdate,
}

/// A change to the install's Settings, naming only what it changes.
///
/// `change` is a JSON merge patch (RFC 7396) over the document as a save
/// takes it. That reads as `get_settings` answers, but for what the reading
/// reports and a save cannot set: `revision`, `listed_model_counts`,
/// `model_effort_choices`, `agent_set_addresses`, `provider_problems`,
/// `restart_required`, `can_restart`, a provider's `has_credential`, a model's `listed`,
/// `missing_from_listing` and `from_listing`, and `sandbox` and the security
/// checks, which are changed through their own routes. Naming one to set it,
/// or a name that is no setting, is refused. A field given a value takes it;
/// an object is merged into the object it names, so
/// `{"sessions": {"archive_after_days": 30}}` changes that one setting and
/// keeps the rest of its section, and `{"generation_presets": {"careful":
/// {"temperature": 0.2}}}` adds or changes one preset; `null` removes an
/// entry from a map, such as a preset or a provider, or clears a setting
/// that can be unset. Where a setting is one of several choices, naming
/// another choice replaces the first: `{"context": {"compaction_threshold":
/// {"tokens": 90000}}}` leaves nothing of a threshold in messages. A list is
/// replaced whole. Everything the change does
/// not name stays as it stands, read when the change is applied, so a
/// change made meanwhile by someone else is kept. The changed document is
/// checked, saved and applied as a save of the whole is.
///
/// An address reads as its origin alone, so a change names one only to set it.
/// An agent gives a provider or the search backend a public address, or one the
/// person has already given such a service. A provider's key is given as
/// `api_key` in its entry, is stored as a secret and never reads back. Choosing
/// `default_model` makes the provider that serves it the default provider too.
/// A choice in `display` that is unset leaves each browser to its own.
///
/// Some settings are the person's alone, on the Providers page or in
/// `config.toml`: attaching a stored secret to a provider, naming the
/// environment variable that holds its key, a provider's program and sign-in
/// directory, and the Python interpreter and browser executable the gateway
/// runs. A provider holding a stored or an environment key keeps its endpoint
/// and its `plaintext_credentials` policy unless the person changes them.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct SettingsChangeRequest {
    /// The settings to change, as a merge patch over the saved document.
    #[ts(type = "Record<string, unknown>")]
    pub change: serde_json::Map<String, serde_json::Value>,
    /// What the caller read of the settings the change was made for, in
    /// the shape of the document and naming only those settings. With it,
    /// the change is made only while the document still holds each as read:
    /// where one has been changed since, nothing is changed and the refusal
    /// names it. A setting read as `null` is one the document did not hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "Record<string, unknown> | null")]
    pub expecting: Option<serde_json::Map<String, serde_json::Value>>,
}

/// Optional search text for a saved or draft provider's model listing.
#[derive(Debug, Clone, Default, Serialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ModelDiscoveryQuery {
    pub q: Option<String>,
}

impl<'de> Deserialize<'de> for ModelDiscoveryQuery {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // A URL that repeats q keeps the last value.
        let mut parameters = HashMap::<String, Option<String>>::deserialize(deserializer)?;
        Ok(Self {
            q: parameters.remove("q").flatten(),
        })
    }
}

/// One model a provider's listing names, by the provider's own id for it,
/// with what the listing declares about it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct DiscoveredModel {
    pub id: String,
    #[serde(flatten)]
    #[ts(flatten)]
    pub listed: ListedCapabilities,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ModelDiscoveryResponse {
    pub provider_id: String,
    pub models: Vec<DiscoveredModel>,
}

/// Which of a provider's models to ask what it does.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct CheckModelRequest {
    /// The provider's own id for the model.
    pub model_id: String,
}

/// How a check of a model went. What it found is on the model's row
/// (`checked`, and `answers` with its source).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ModelCheckResponse {
    /// Why the model could not be asked, where it could not. Its answers
    /// are left as they were, or not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
    /// The upstream provider a relay named as answering, which is what the
    /// findings are kept for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through: Option<String>,
    /// How many requests were sent. Each is among the recorded model calls
    /// with its cost.
    pub requests: u32,
    /// Why each request that failed did, in the order they were sent. A
    /// refusal can itself be an answer, as from an
    /// endpoint whose model takes no tools.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub failures: Vec<String>,
}

/// A provider's protocol and model rows as the Settings page holds them,
/// saved or not, to be answered with what a turn on that provider does
/// with each model.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct ProviderCapabilitiesRequest {
    pub protocol: ProviderProtocol,
    /// Model rows keyed as in the catalogue.
    pub models: BTreeMap<String, ModelCapabilitiesDraft>,
}

/// One model row: the model the provider serves, and the effort control the
/// row declares, if it declares one.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct ModelCapabilitiesDraft {
    pub model_id: String,
    /// The API the row is spoken to in, on an `openai` provider; Chat
    /// Completions where none is named.
    #[serde(default)]
    pub api: Option<OpenAiApi>,
    #[serde(default)]
    pub effort: Option<EffortCapability>,
    /// The request fields the row names for its effort, if it names any.
    #[serde(default)]
    pub effort_parameters: Option<EffortParameters>,
    /// The effort control the provider's model listing declares for the
    /// row, which applies where the row declares none.
    #[serde(default)]
    pub listed_effort: Option<EffortCapability>,
    /// The request fields the provider's model listing declares for the
    /// row's effort, which apply where the row names none.
    #[serde(default)]
    pub listed_effort_parameters: Option<EffortParameters>,
    /// The default effort the provider's model listing gives the row.
    #[serde(default)]
    pub listed_default_effort: Option<Effort>,
}

/// What a turn on the provider does with each model row.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
pub struct ProviderCapabilitiesResponse {
    /// Whether the provider can be sent a model's earlier reasoning, and so
    /// whether a row's earlier-reasoning setting can be honoured.
    pub sends_earlier_reasoning: bool,
    /// What each row's model offers someone choosing its effort: the
    /// levels it is served at as asked, lowest first and empty where the
    /// provider's requests carry no effort for it, and for a reasoning
    /// switch the level that spells "on".
    pub effort_choices: BTreeMap<String, EffortChoices>,
    /// Whether a model on the provider takes reasoning a plugin's step
    /// supplies, where its row sets nothing.
    pub accepts_supplied_reasoning: ProtocolDefault,
    /// Whether the provider drops reasoning from replies before the latest
    /// user message, where a row sets nothing.
    pub drops_earlier_reasoning: ProtocolDefault,
    /// Whether a change of effort loses the provider's prompt cache, where
    /// a row sets nothing, for each row: the answer turns on the model as
    /// well as the protocol, since a Claude model relayed by another
    /// endpoint reads Anthropic's cache.
    pub effort_change_costs_cache: BTreeMap<String, ProtocolDefault>,
    /// Whether the provider's adapter can carry images at all, and so
    /// whether a row may be set to read them.
    pub carries_images: bool,
    /// Whether a model on the provider reads images, where neither its row
    /// nor the provider's model listing says.
    pub reads_images: ProtocolDefault,
    /// Whether a model on the provider takes tools, where neither its row
    /// nor the provider's model listing says.
    pub supports_tools: ProtocolDefault,
    /// Whether the provider's adapter can put a row's effort level and
    /// on/off switch under fields of the row's choosing.
    pub carries_effort_parameters: bool,
}

/// The answer a provider's protocol gives a model that sets nothing of its
/// own, and what that answer rests on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
pub struct ProtocolDefault {
    pub answer: bool,
    pub grounds: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct RestartStatusResponse {
    pub restart_required: bool,
    pub can_restart: bool,
    pub guidance: String,
}

#[cfg(test)]
mod tests {
    /// What a later check does to what is held: a failure takes no found
    /// answer away, one that could not tell does, and one made over the
    /// other API clears what this one found.
    #[test]
    fn a_later_check_replaces_only_what_it_answers_or_contradicts() {
        use super::{Checked, CheckedCapabilities, DateTime, OpenAiApi};
        let over = |api, answer, failed| CheckedCapabilities {
            asked_over: Some(api),
            reads_images: Some(Checked {
                answer,
                failed,
                checked_at: DateTime::UNIX_EPOCH,
            }),
            ..CheckedCapabilities::default()
        };
        let chat = OpenAiApi::ChatCompletions;
        let found = CheckedCapabilities {
            supports_tools: Some(Checked {
                answer: Some(true),
                failed: false,
                checked_at: DateTime::UNIX_EPOCH,
            }),
            ..over(chat, Some(true), false)
        };
        let after = |newer| {
            let mut held = found.clone();
            held.take_from(newer);
            held
        };
        assert_eq!(after(over(chat, None, true)), found);
        let could_not_tell = after(over(chat, None, false));
        assert_eq!(could_not_tell.reads_images.unwrap().answer, None);
        assert_eq!(could_not_tell.supports_tools, found.supports_tools);
        let other = over(OpenAiApi::Responses, Some(false), false);
        assert_eq!(after(other.clone()), other);
    }

    /// A switch may not share the field the level goes in, whether the
    /// model names that field or the level takes Chat Completions' own.
    #[test]
    fn a_switch_in_the_level_field_is_refused() {
        use super::{EffortParameters, ParameterPlacement, RequestParameter};
        let field = |key: &str, placement| RequestParameter {
            key: key.to_owned(),
            placement,
        };
        let refused = |parameters: EffortParameters| {
            parameters
                .validate()
                .expect_err("the switch would overwrite the level")
        };
        refused(EffortParameters {
            level: None,
            switch: Some(field("reasoning_effort", ParameterPlacement::Body)),
            ..EffortParameters::default()
        });
        refused(EffortParameters {
            level: Some(field("strength", ParameterPlacement::ChatTemplateKwargs)),
            switch: Some(field("strength", ParameterPlacement::ChatTemplateKwargs)),
            ..EffortParameters::default()
        });
        assert!(
            EffortParameters {
                level: None,
                switch: Some(field(
                    "reasoning_effort",
                    ParameterPlacement::ChatTemplateKwargs
                )),
                ..EffortParameters::default()
            }
            .validate()
            .is_ok()
        );
        assert!(
            EffortParameters {
                level: Some(field("strength", ParameterPlacement::ChatTemplateKwargs)),
                switch: Some(field("reasoning_effort", ParameterPlacement::Body)),
                ..EffortParameters::default()
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn delegation_depth_schema_requires_at_least_one() {
        let schema = serde_json::to_value(schemars::schema_for!(super::SessionsConfig)).unwrap();
        assert_eq!(
            schema["properties"]["max_delegation_depth"]["minimum"].as_f64(),
            Some(1.0),
            "published delegation depth minimum matches settings validation"
        );
    }

    #[test]
    fn delegation_depth_declaration_defaults_overlays_and_validates() {
        use crate::client::settings_section::SettingsSection;
        let defaults = super::SessionsConfig::default();
        assert_eq!(
            serde_json::to_value(defaults).unwrap()["max_delegation_depth"],
            4,
            "four child levels are allowed by default"
        );
        let base: super::PartialSessionsConfig =
            serde_json::from_value(serde_json::json!({"max_delegation_depth": 2})).unwrap();
        let overlay: super::PartialSessionsConfig =
            serde_json::from_value(serde_json::json!({"archive_after_days": 12})).unwrap();
        let resolved = base.overlay(overlay).resolve();
        assert_eq!(
            serde_json::to_value(&resolved).unwrap()["max_delegation_depth"],
            2
        );
        assert_eq!(resolved.archive_after_days, 12);
        let round_trip = super::PartialSessionsConfig::from(resolved.clone()).resolve();
        assert_eq!(round_trip, resolved);
        assert!(resolved.problems().is_empty());
        let invalid: super::SessionsConfig = serde_json::from_value(
            serde_json::json!({"archive_after_days": 7, "max_delegation_depth": 0}),
        )
        .unwrap();
        assert!(
            invalid
                .problems()
                .iter()
                .any(|problem| problem.field == "max_delegation_depth"),
            "the declaration refuses an unbounded zero limit"
        );
        assert!(
            serde_json::from_value::<super::PartialSessionsConfig>(
                serde_json::json!({"max_delegation_depth": "two"})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<super::PartialSessionsConfig>(
                serde_json::json!({"delegation_depth": 2})
            )
            .is_err()
        );
    }

    use super::*;

    #[test]
    fn a_reasoning_switch_is_offered_as_off_and_the_level_that_spells_on() {
        let switch = EffortCapability::Switch.choices();
        assert_eq!(switch.levels, [Effort::Off]);
        assert_eq!(switch.switch_on, Some(Effort::SWITCH_ON));
        assert_ne!(Effort::SWITCH_ON, Effort::Off);
        assert!(Effort::ALL.into_iter().all(|level| switch.serves(level)));
        assert_eq!(
            serde_json::to_value(&switch).unwrap(),
            serde_json::json!({"levels": ["off"], "switch_on": "medium"})
        );

        let named = EffortCapability::Levels {
            levels: vec![Effort::High, Effort::Low],
            can_disable: true,
        }
        .choices();
        assert_eq!(named.levels, [Effort::Off, Effort::Low, Effort::High]);
        assert_eq!(named.switch_on, None);
        assert!(named.serves(Effort::Low) && !named.serves(Effort::Medium));
        assert_eq!(
            serde_json::to_value(&named).unwrap(),
            serde_json::json!({"levels": ["off", "low", "high"]})
        );

        let none = EffortCapability::None.choices();
        assert_eq!(none, EffortChoices::default());
        assert!(!none.serves(Effort::Off));

        // A listing's default for a switch stands whichever level spells it.
        for default_effort in [Effort::Off, Effort::SWITCH_ON, Effort::High] {
            let listed = ListedCapabilities {
                effort: Some(EffortCapability::Switch),
                default_effort: Some(default_effort),
                ..ListedCapabilities::default()
            }
            .validated();
            assert_eq!(listed.default_effort, Some(default_effort));
        }
    }

    #[test]
    fn effort_levels_are_ordered_lowest_first_and_spelled_on_the_wire() {
        assert!(Effort::Off < Effort::Minimal && Effort::Xhigh < Effort::Max);
        let spelled: Vec<&str> = Effort::ALL.iter().map(|level| level.as_str()).collect();
        assert_eq!(
            spelled,
            ["off", "minimal", "low", "medium", "high", "xhigh", "max"]
        );
        for level in Effort::ALL {
            let wire = serde_json::to_value(level).unwrap();
            assert_eq!(wire, serde_json::json!(level.as_str()));
        }
    }

    #[test]
    fn a_capability_declaration_is_tagged_by_its_control() {
        let levels = EffortCapability::Levels {
            levels: vec![Effort::Low, Effort::High],
            can_disable: true,
        };
        assert_eq!(
            serde_json::to_value(&levels).unwrap(),
            serde_json::json!({"control": "levels", "levels": ["low", "high"], "can_disable": true})
        );
        let budget: EffortCapability = serde_json::from_value(serde_json::json!({
            "control": "budget", "min_tokens": 1024, "max_tokens": 32000, "can_disable": false
        }))
        .unwrap();
        assert!(matches!(
            budget,
            EffortCapability::Budget {
                min_tokens: 1024,
                ..
            }
        ));
    }

    #[test]
    fn a_declaration_that_cannot_be_honoured_is_refused() {
        let off_as_level = EffortCapability::Levels {
            levels: vec![Effort::Off],
            can_disable: false,
        };
        assert!(off_as_level.validate().unwrap_err().contains("can_disable"));
        let empty = EffortCapability::Levels {
            levels: vec![],
            can_disable: true,
        };
        assert!(empty.validate().is_err());
        let inverted = EffortCapability::Budget {
            min_tokens: 10,
            max_tokens: 5,
            can_disable: false,
        };
        assert!(inverted.validate().unwrap_err().contains("inverted"));
        assert!(EffortCapability::None.validate().is_ok());
    }
}
