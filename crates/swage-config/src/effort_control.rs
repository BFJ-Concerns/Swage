//! The effort control a request carries for a model: what each protocol's
//! adapter documents for the models it serves, and what a turn is served
//! once a catalogue declaration is weighed against it.
//!
//! This is the one answer the turn, the Settings page, the configuration
//! tools and configuration validation all read, so it sits below every one
//! of them. The provider adapters express the resolved control on the wire.

use swage_core::{Effort, EffortCapability};

use crate::Protocol;

impl Protocol {
    /// The effort control this protocol's adapter documents for `model`;
    /// `None` where it cannot vouch for the model, or where the protocol's
    /// runtime has no per-model account (a plugin's adapter).
    pub fn documented_effort_capability(&self, model: &str) -> Option<EffortCapability> {
        match self {
            Self::Anthropic => anthropic_effort_capability(model),
            Self::OpenAi | Self::OpenAiResponses | Self::OpenRouter => {
                openai_model_effort_capability(model)
            }
            Self::Google => google_effort_capability(model),
            Self::Codex => codex_effort_capability(model),
            // Their listings give each model's own levels.
            Self::Antigravity | Self::ClaudeSubscription | Self::Plugin => None,
        }
    }

    /// The effort control a request on this protocol carries for `model`:
    /// the model's declared control where the adapter puts that shape in a
    /// request (through `parameters`, where the model names its own
    /// fields), else none; without a declaration, the control the adapter
    /// documents for the model. [`EffortCapability::None`] means no turn on
    /// the model sends an effort.
    pub fn served_effort_capability(
        &self,
        model: &str,
        declared: Option<EffortCapability>,
        parameters: Option<&crate::EffortParameters>,
    ) -> EffortCapability {
        match declared {
            Some(declared) if self.carries_effort(&declared, parameters) => Some(declared),
            Some(_) => None,
            None => self.documented_effort_capability(model),
        }
        .unwrap_or(EffortCapability::None)
    }
}

/// Codex's app-server accepts the documented named per-turn effort control
/// for current Codex models. Other route model ids defer to the catalogue.
pub fn codex_effort_capability(model: &str) -> Option<EffortCapability> {
    model
        .trim()
        .to_ascii_lowercase()
        .starts_with("gpt-5.")
        .then_some(EffortCapability::Levels {
            levels: vec![Effort::Low, Effort::Medium, Effort::High, Effort::Xhigh],
            can_disable: false,
        })
}

/// The effort control Anthropic documents for the Messages API, per model:
/// named levels on `output_config.effort`, with adaptive thinking beside
/// them, and `thinking.type = "disabled"` as a true off where the model has
/// one. The levels are those platform.claude.com/docs/en/build-with-claude/effort
/// gives each model (read 2026-12-08): `low`, `medium` and `high` on every
/// model that takes effort, `max` on Opus 4.6 and later, Sonnet 4.6 and
/// later and Haiku 5.5, and `xhigh` on the same models less Opus 4.6,
/// Sonnet 4.6 and Mythos Preview. Whether thinking can be switched off is
/// the "disabled" column of the per-model table at
/// platform.claude.com/docs/en/build-with-claude/thinking (read
/// 2026-12-08): Fable, Mythos, Opus 5.5 and Sonnet 5.5 refuse it. An id matches exactly or with a dated snapshot
/// suffix, as `anthropic_output_limit` matches it. `None` for a model the
/// page does not list, whose effort the adapter cannot vouch for.
pub fn anthropic_effort_capability(model: &str) -> Option<EffortCapability> {
    const TO_XHIGH_AND_MAX: &[Effort] = &[
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::Xhigh,
        Effort::Max,
    ];
    const TO_MAX: &[Effort] = &[Effort::Low, Effort::Medium, Effort::High, Effort::Max];
    const TO_HIGH: &[Effort] = &[Effort::Low, Effort::Medium, Effort::High];
    // Longer ids first, so `claude-opus-5-5` is not read as `claude-opus-5`.
    const DOCUMENTED: &[(&str, &[Effort], bool)] = &[
        ("claude-fable-5-2", TO_XHIGH_AND_MAX, false),
        ("claude-mythos-5-2", TO_XHIGH_AND_MAX, false),
        ("claude-fable-5-1", TO_XHIGH_AND_MAX, false),
        ("claude-mythos-5-1", TO_XHIGH_AND_MAX, false),
        ("claude-mythos-preview", TO_MAX, false),
        ("claude-fable-5", TO_XHIGH_AND_MAX, false),
        ("claude-mythos-5", TO_XHIGH_AND_MAX, false),
        ("claude-opus-5-5", TO_XHIGH_AND_MAX, false),
        ("claude-opus-5", TO_XHIGH_AND_MAX, true),
        ("claude-sonnet-5-5", TO_XHIGH_AND_MAX, false),
        ("claude-sonnet-5", TO_XHIGH_AND_MAX, true),
        ("claude-haiku-5-5", TO_XHIGH_AND_MAX, true),
        ("claude-opus-4-8", TO_XHIGH_AND_MAX, true),
        ("claude-opus-4-7", TO_XHIGH_AND_MAX, true),
        ("claude-opus-4-6", TO_MAX, true),
        ("claude-sonnet-4-6", TO_MAX, true),
        ("claude-opus-4-5", TO_HIGH, true),
        ("claude-opus-4-5@20251101", TO_HIGH, true),
    ];
    let model = model.trim().to_ascii_lowercase();
    DOCUMENTED
        .iter()
        .find(|(id, _, _)| matches_anthropic_model_id(&model, id))
        .map(|(_, levels, can_disable)| EffortCapability::Levels {
            levels: levels.to_vec(),
            can_disable: *can_disable,
        })
}

/// Whether `model` (trimmed and lower-cased) is the Anthropic id `id`
/// itself or a dated snapshot of it (`-` and eight ASCII digits).
pub fn matches_anthropic_model_id(model: &str, id: &str) -> bool {
    model.strip_prefix(id).is_some_and(|suffix| {
        suffix.is_empty()
            || suffix.strip_prefix('-').is_some_and(|date| {
                date.len() == 8 && date.bytes().all(|byte| byte.is_ascii_digit())
            })
    })
}

/// The effort control OpenAI documents for its GPT reasoning models, shared
/// by Chat Completions (`reasoning_effort`) and the Responses API
/// (`reasoning.effort`): `none` through `xhigh`, where `none` is the
/// model's own off. `max` is not a level the control accepts.
pub fn openai_effort_capability() -> EffortCapability {
    EffortCapability::Levels {
        levels: vec![
            Effort::Minimal,
            Effort::Low,
            Effort::Medium,
            Effort::High,
            Effort::Xhigh,
        ],
        can_disable: true,
    }
}

/// Whether a model id names one of OpenAI's own reasoning models — the
/// models the documented control is known to accept. The Chat Completions
/// adapter also serves arbitrary OpenAI-compatible endpoints, whose models
/// the adapter cannot vouch for: those answer `None`, and the catalogue's
/// own declaration governs.
pub fn is_openai_reasoning_model(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    // Gateways can qualify OpenAI's ids. Ignore only that vendor's
    // prefix for recognition, keeping the full id for routing and replay.
    let model = model.strip_prefix("openai/").unwrap_or(&model);
    model.starts_with("gpt-5")
        || model == "gpt-6"
        || model.starts_with("gpt-6.")
        || model.starts_with("gpt-6-")
        || model.starts_with("o1")
        || model.starts_with("o3")
        || model.starts_with("o4")
}

pub fn openai_model_effort_capability(model: &str) -> Option<EffortCapability> {
    is_openai_reasoning_model(model).then(openai_effort_capability)
}

/// The documented Gemini 2.5 Flash control is a numeric thinking budget from
/// zero through 24,576 tokens. The adapter vouches only for that family;
/// catalogue declarations govern every other Google model.
pub fn google_effort_capability(model: &str) -> Option<EffortCapability> {
    let model = model.trim().to_ascii_lowercase();
    if model.starts_with("gemini-2.5-flash-lite") {
        Some(EffortCapability::Budget {
            min_tokens: 512,
            max_tokens: 24_576,
            can_disable: true,
        })
    } else if model.starts_with("gemini-2.5-flash") {
        Some(EffortCapability::Budget {
            min_tokens: 1,
            max_tokens: 24_576,
            can_disable: true,
        })
    } else {
        None
    }
}
