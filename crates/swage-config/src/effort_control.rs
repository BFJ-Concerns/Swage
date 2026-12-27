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
        // Google's zero is the disable command, never a reasoning level.
        // Listings and saved ranges may include it. Keep the positive part
        // for named efforts and let only can_disable offer Off.
        if let (
            Self::Google,
            Some(EffortCapability::Budget {
                min_tokens: 0,
                max_tokens,
                can_disable,
            }),
        ) = (self, &declared)
        {
            let min_tokens = google_budget_floor(model).unwrap_or(1);
            return if min_tokens <= *max_tokens {
                EffortCapability::Budget {
                    min_tokens,
                    max_tokens: *max_tokens,
                    can_disable: *can_disable,
                }
            } else if *can_disable {
                EffortCapability::OffOnly
            } else {
                EffortCapability::None
            };
        }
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
    let EffortCapability::Levels { mut levels, .. } = openai_model_effort_capability(model)? else {
        return None;
    };
    // The installed program carries named levels, never an explicit off.
    levels.retain(|level| {
        matches!(
            level,
            Effort::Low | Effort::Medium | Effort::High | Effort::Xhigh
        )
    });
    Some(EffortCapability::Levels {
        levels,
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

/// Whether to request reasoning for replay. This family check is broader
/// than the set of models with documented effort levels.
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

/// The named efforts accepted by each OpenAI model, shared by Responses
/// and Chat Completions. See developers.openai.com/api/docs/models/ and
/// its individual model pages (2026-12-26). Recognising a reasoning
/// family for replay does not establish the levels of a new variant.
pub fn openai_model_effort_capability(model: &str) -> Option<EffortCapability> {
    use Effort::{High, Low, Max, Medium, Minimal, Xhigh};
    let id = model.trim().to_ascii_lowercase();
    let id = id.strip_prefix("openai/").unwrap_or(&id);
    // Dated snapshots use the same control as their base model.
    let id = id
        .split_at_checked(id.len().saturating_sub(11))
        .filter(|(_, suffix)| {
            suffix.len() == 11 && chrono::NaiveDate::parse_from_str(suffix, "-%Y-%m-%d").is_ok()
        })
        .map_or(id, |(base, _)| base);
    let (levels, can_disable) = match id {
        "gpt-5" | "gpt-5-mini" | "gpt-5-nano" => (vec![Minimal, Low, Medium, High], false),
        "gpt-5-pro" => (vec![High], false),
        "gpt-5.1" => (vec![Low, Medium, High], true),
        "gpt-5.2" | "gpt-5.4" | "gpt-5.4-mini" | "gpt-5.4-nano" | "gpt-5.5" => {
            (vec![Low, Medium, High, Xhigh], true)
        }
        "gpt-5.2-pro" | "gpt-5.4-pro" | "gpt-5.5-pro" => (vec![Medium, High, Xhigh], false),
        "gpt-5-codex" | "gpt-5.1-codex" | "gpt-5.1-codex-mini" | "o1" | "o3" | "o3-mini"
        | "o4-mini" => (vec![Low, Medium, High], false),
        "gpt-5.1-codex-max" | "gpt-5.2-codex" | "gpt-5.3-codex" => {
            (vec![Low, Medium, High, Xhigh], false)
        }
        "gpt-5.6" | "gpt-5.6-luna" | "gpt-5.6-terra" | "gpt-5.6-sol" | "gpt-6-luna"
        | "gpt-6-sol" | "gpt-6.1-terra" => (vec![Low, Medium, High, Xhigh, Max], true),
        "gpt-6.1-sol" | "gpt-6.2-sol" | "gpt-6.3-astra" => {
            (vec![Low, Medium, High, Xhigh, Max], false)
        }
        _ => return None,
    };
    Some(EffortCapability::Levels {
        levels,
        can_disable,
    })
}

/// The documented Gemini 2.5 Flash control is a numeric thinking budget from
/// zero through 24,576 tokens. The adapter vouches only for that family;
/// catalogue declarations govern every other Google model.
pub fn google_effort_capability(model: &str) -> Option<EffortCapability> {
    Some(EffortCapability::Budget {
        min_tokens: google_budget_floor(model)?,
        max_tokens: 24_576,
        can_disable: true,
    })
}

fn google_budget_floor(model: &str) -> Option<u32> {
    let model = model.trim().to_ascii_lowercase();
    if model.starts_with("gemini-2.5-flash-lite") {
        Some(512)
    } else if model.starts_with("gemini-2.5-flash") {
        Some(1)
    } else {
        None
    }
}

#[test]
fn google_reserves_zero_for_off_in_listed_and_saved_budgets() {
    use crate::ModelEndpointConfig;
    for can_disable in [false, true] {
        for max_tokens in [0, 1, 511, 512, 24576] {
            let budget = EffortCapability::Budget {
                min_tokens: 0,
                max_tokens,
                can_disable,
            };
            for own in [false, true] {
                let mut row = ModelEndpointConfig {
                    model_id: "gemini-2.5-flash-lite".into(),
                    ..Default::default()
                };
                if own {
                    row.capabilities.effort = Some(budget.clone());
                } else {
                    row.listed.effort = Some(budget.clone());
                }
                let choices = row.effort_choices(&Protocol::Google);
                assert_eq!(choices.serves(Effort::Off), can_disable);
                assert_eq!(choices.serves(Effort::Minimal), max_tokens >= 512);
                assert_eq!(row.served_effort(&Protocol::Plugin), budget);
            }
        }
    }
}

#[test]
fn openai_choices_follow_the_model_on_each_api() {
    use Effort::{High, Low, Max, Medium, Minimal, Off, Xhigh};
    let cases: &[(&str, &[Effort])] = &[
        ("gpt-5-pro", &[High]),
        ("gpt-5-2025-08-07", &[Minimal, Low, Medium, High]),
        ("gpt-5.1", &[Off, Low, Medium, High]),
        ("gpt-5.2", &[Off, Low, Medium, High, Xhigh]),
        ("gpt-5.4-mini", &[Off, Low, Medium, High, Xhigh]),
        ("openai/gpt-5.5", &[Off, Low, Medium, High, Xhigh]),
        ("gpt-5.2-pro", &[Medium, High, Xhigh]),
        ("gpt-5.4-pro-2026-03-05", &[Medium, High, Xhigh]),
        ("gpt-5.5-pro", &[Medium, High, Xhigh]),
        ("gpt-5.3-codex", &[Low, Medium, High, Xhigh]),
        ("o3-mini", &[Low, Medium, High]),
        ("gpt-5.6-terra", &[Off, Low, Medium, High, Xhigh, Max]),
        ("gpt-6-luna", &[Off, Low, Medium, High, Xhigh, Max]),
        ("gpt-6.1-sol", &[Low, Medium, High, Xhigh, Max]),
        ("gpt-6.2-sol", &[Low, Medium, High, Xhigh, Max]),
        ("gpt-6.3-astra", &[Low, Medium, High, Xhigh, Max]),
        ("gpt-5-chat-latest", &[]),
        ("gpt-5-pro-other", &[]),
        ("o123", &[]),
    ];
    assert_eq!(
        codex_effort_capability("gpt-5.5-pro")
            .unwrap()
            .levels_served_as_asked(),
        [Medium, High, Xhigh]
    );
    assert_eq!(
        codex_effort_capability("gpt-5.1")
            .unwrap()
            .levels_served_as_asked(),
        [Low, Medium, High]
    );
    for &(id, expected) in cases {
        for protocol in [
            Protocol::OpenAi,
            Protocol::OpenAiResponses,
            Protocol::OpenRouter,
        ] {
            let row = crate::ModelEndpointConfig {
                model_id: id.into(),
                ..Default::default()
            };
            assert_eq!(
                row.effort_choices(&protocol).levels,
                expected,
                "{protocol:?} {id}"
            );
        }
    }
}
