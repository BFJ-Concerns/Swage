//! Reading what a provider's model listing declares about each model.
//!
//! An OpenAI-shaped listing is a `{"data": [...]}` document, one entry per
//! model, and the formats that extend it each say different things in
//! different places. Every format is a reader from one entry to
//! [`ListedCapabilities`]: it fills what that format declares and leaves the
//! rest unset. An entry is read by every reader, the more specific first,
//! and a value one reader sets is not replaced by a later one. Adding a
//! format is adding a reader to [`READERS`].
//!
//! A listing entry may also say what a model can do in Swage's own words,
//! under `swage` ([`read_swage_block`]). That is the place for whatever the
//! formats below have no field for, and the way a plugin says it: a
//! provider wrapper rewrites the listing on its way in, from whatever its
//! endpoint gives, before any reader sees it.
//!
//! What a reader cannot honour as written — an effort level Swage has no
//! name for, a request field that would overwrite one the adapter writes
//! for itself — is left unset rather than guessed at
//! ([`ListedCapabilities::validated`]). Media cost tables are not read.

use serde_json::Value;
use swage_protocol::client::settings::{
    DiscoveredModel, Effort, EffortCapability, ListedCapabilities,
};

type Reader = fn(&Value) -> ListedCapabilities;

/// Every format a listing entry is read in, the more specific first.
const READERS: &[Reader] = &[
    read_openrouter,
    read_reasoning_without_levels,
    read_openai_compatible,
];

/// Every model an OpenAI-shaped listing names, with what it declares, or
/// `None` where the body cannot say which models are present: it holds no
/// `data` list, or its list has entries and none of them names a model by
/// a string `id` that is not blank. An entry without one is skipped.
pub(crate) fn read_listing(body: &Value) -> Option<Vec<DiscoveredModel>> {
    let entries = body.get("data")?.as_array()?;
    let models: Vec<DiscoveredModel> = entries.iter().filter_map(read_entry).collect();
    (entries.is_empty() || !models.is_empty()).then_some(models)
}

fn read_entry(entry: &Value) -> Option<DiscoveredModel> {
    let id = entry
        .get("id")?
        .as_str()
        .filter(|id| !id.trim().is_empty())?
        .to_owned();
    Some(DiscoveredModel {
        id,
        listed: read_swage_block(entry.get("swage"), READERS.iter().map(|read| read(entry))),
    })
}

/// Swage's own account of a model under the entry's `swage` key, in the
/// fields and shapes of [`ListedCapabilities`], which are those a plugin
/// adapter's `models` answers with. It is read first, since it is written
/// for Swage, and it alone can carry where a request puts the effort level
/// and switch (`effort_parameters`), how far earlier reasoning is sent back
/// (`reasoning_replay`) and whether a change of effort costs the provider's
/// cache (`effort_change_costs_cache`). Each field is read on its own: one
/// that is not in Swage's shape for it is left unset, and the rest of the
/// block still counts.
pub(super) fn read_swage_block(
    block: Option<&Value>,
    native: impl IntoIterator<Item = ListedCapabilities>,
) -> ListedCapabilities {
    let mut listed = ListedCapabilities::default();
    if let Some(block) = block.and_then(Value::as_object) {
        for (key, value) in block {
            let field = serde_json::Map::from_iter([(key.clone(), value.clone())]);
            if let Ok(fields) = serde_json::from_value::<ListedCapabilities>(Value::Object(field)) {
                listed.fill_from(fields);
            }
        }
        listed.name = listed.name.as_deref().and_then(string_value);
        listed.context_window = listed.context_window.filter(|limit| *limit > 0);
        listed.output_limit = listed.output_limit.filter(|limit| *limit > 0);
        listed = listed.validated();
    }
    for mut fields in native {
        // A switch's on/off default says nothing about named levels.
        if fields.effort == Some(EffortCapability::Switch)
            && listed
                .effort
                .as_ref()
                .is_some_and(|effort| *effort != EffortCapability::Switch)
        {
            fields.default_effort = None;
        }
        // A block can give just a default. Check it against the first
        // available control before letting it displace that control's default.
        if listed.effort.is_none() {
            listed.effort = fields.effort.take();
            listed = listed.validated();
        }
        listed.fill_from(fields);
    }
    listed.validated()
}

/// The fields every OpenAI-compatible server may give: a display `name`
/// and a context size under `context_length` (OpenRouter, LiteLLM),
/// `context_window` or `max_model_len` (vLLM).
/// Some servers (Together AI among them) also name each model's kind under
/// `type`.
fn read_openai_compatible(entry: &Value) -> ListedCapabilities {
    ListedCapabilities {
        name: string(entry.get("name")),
        context_window: ["context_length", "context_window", "max_model_len"]
            .into_iter()
            .find_map(|key| tokens(entry.get(key))),
        answers_chat: string(entry.get("type")).and_then(|kind| kind_answers_chat(&kind)),
        ..ListedCapabilities::default()
    }
}

/// Whether a model of the kind a listing names answers chat: no for the
/// kinds a conversation cannot run on, yes for a chat or language model,
/// and unsaid for a word that names no kind (`model`).
fn kind_answers_chat(kind: &str) -> Option<bool> {
    match kind.trim().to_ascii_lowercase().as_str() {
        "embed" | "embedding" | "embeddings" | "rerank" | "reranker" | "reranking"
        | "transcribe" | "transcription" | "asr" | "stt" | "speech-to-text" | "tts"
        | "text-to-speech" | "moderation" | "image" | "image-generation" => Some(false),
        "chat" | "language" | "code" | "llm" => Some(true),
        _ => None,
    }
}

/// Whether a model with these modalities answers chat: one that cannot
/// take text in, or cannot give it back, does not.
fn modalities_answer_chat(modalities: Option<Vec<String>>) -> Option<bool> {
    modalities.map(|modalities| modalities.iter().any(|modality| modality == "text"))
}

/// A listing that says a model reasons and names no levels: Chutes's
/// `supported_features` naming `reasoning`, OpenRouter's
/// `supported_parameters` naming it, or Phala's `reasoning.default_enabled`.
/// Such a model reasons, and its reasoning switches on or off, starting on
/// or off as `default_enabled` says; where the listing says reasoning is
/// mandatory there is nothing to set. A reader earlier in [`READERS`] that
/// names levels takes precedence, and the switch gives way to levels an
/// adapter documents for the model's id
/// (`ModelEndpointConfig::declared_effort`).
fn read_reasoning_without_levels(entry: &Value) -> ListedCapabilities {
    let names_reasoning = |key: &str| {
        strings(entry.get(key)).is_some_and(|names| names.iter().any(|name| name == "reasoning"))
    };
    let reasoning = entry
        .get("reasoning")
        .filter(|reasoning| reasoning.is_object());
    let mandatory = reasoning
        .and_then(|reasoning| reasoning.get("mandatory"))
        .and_then(Value::as_bool)
        == Some(true);
    let default_enabled = reasoning
        .and_then(|reasoning| reasoning.get("default_enabled"))
        .and_then(Value::as_bool);
    let reasons = mandatory
        || names_reasoning("supported_features")
        || names_reasoning("supported_parameters")
        || default_enabled.is_some();
    if !reasons {
        return ListedCapabilities::default();
    }
    // Reasoning that is always on with no levels named leaves nothing to
    // set; stating that as no control keeps an adapter's documented levels,
    // `off` among them, from standing in for what the listing says.
    ListedCapabilities {
        reasons: Some(true),
        effort: Some(if mandatory {
            EffortCapability::None
        } else {
            EffortCapability::Switch
        }),
        default_effort: default_enabled.filter(|_| !mandatory).map(|enabled| {
            if enabled {
                Effort::SWITCH_ON
            } else {
                Effort::Off
            }
        }),
        ..ListedCapabilities::default()
    }
}

/// OpenRouter's listing (openrouter.ai/docs/guides/overview/models, read
/// 2026-12-08): input modalities under `architecture.input_modalities`, the
/// request parameters a model takes under `supported_parameters` (`tools`
/// among them), the serving provider's limits under `top_provider`, and,
/// for some models, a `reasoning` object naming `supported_efforts`,
/// `default_effort` and whether reasoning is `mandatory`.
fn read_openrouter(entry: &Value) -> ListedCapabilities {
    let modalities = modality_names(entry.pointer("/architecture/input_modalities"));
    let parameters = strings(entry.get("supported_parameters"));
    let reasoning = entry.get("reasoning");
    let mut efforts = reasoning
        .map(|reasoning| levels(reasoning.get("supported_efforts")))
        .unwrap_or_default();
    let can_disable = reasoning
        .and_then(|r| r.get("mandatory"))
        .and_then(Value::as_bool)
        != Some(true);
    let names_off = efforts.contains(&Effort::Off);
    efforts.retain(|level| *level != Effort::Off);
    // `architecture.modality` reads `<inputs>-><outputs>`, each joined by
    // `+`, for a listing that gives no list of its own on either side.
    let modality = string(entry.pointer("/architecture/modality"));
    let modality_side = |side: usize| {
        modality.as_deref().and_then(|modality| {
            let (inputs, outputs) = modality.split_once("->")?;
            let names = if side == 0 { inputs } else { outputs };
            let names: Vec<String> = names
                .split('+')
                .map(|name| name.trim().to_ascii_lowercase())
                .filter(|name| !name.is_empty())
                .collect();
            (!names.is_empty()).then_some(names)
        })
    };
    let input_modalities = modalities.or_else(|| modality_side(0));
    let output_modalities = modality_names(entry.pointer("/architecture/output_modalities"))
        .or_else(|| modality_side(1));
    ListedCapabilities {
        context_window: tokens(entry.pointer("/top_provider/context_length")),
        output_limit: tokens(entry.pointer("/top_provider/max_completion_tokens")),
        answers_chat: modalities_answer_chat(output_modalities)
            .filter(|answers| !answers)
            .or_else(|| {
                modalities_answer_chat(input_modalities.clone()).filter(|answers| !answers)
            }),
        reads_images: input_modalities
            .as_ref()
            .map(|modalities| modalities.iter().any(|m| m == "image")),
        several_tool_calls: parameters.as_ref().and_then(|names| {
            names
                .iter()
                .any(|name| name == "parallel_tool_calls")
                .then_some(true)
        }),
        supports_tools: parameters.map(|parameters| parameters.iter().any(|p| p == "tools")),
        // Reasoning can be switched off unless the listing says it is
        // mandatory.
        effort: if !efforts.is_empty() {
            Some(EffortCapability::Levels {
                levels: efforts,
                can_disable,
            })
        } else {
            (names_off && can_disable).then_some(EffortCapability::OffOnly)
        },
        default_effort: reasoning.and_then(|reasoning| level(reasoning.get("default_effort"))),
        ..ListedCapabilities::default()
    }
}

/// The levels a listing's list names, in Swage's words. A name Swage has
/// no level for is left out.
fn levels(value: Option<&Value>) -> Vec<Effort> {
    let mut levels = Vec::new();
    let names = match value {
        Some(Value::String(list)) => list.split(',').map(str::to_owned).collect(),
        _ => strings(value).unwrap_or_default(),
    };
    for name in names {
        match effort(&name) {
            None => {}
            Some(level) if !levels.contains(&level) => levels.push(level),
            Some(_) => {}
        }
    }
    levels
}

fn level(value: Option<&Value>) -> Option<Effort> {
    string(value).and_then(|name| effort(&name))
}

fn effort(name: &str) -> Option<Effort> {
    match name.trim().to_ascii_lowercase().as_str() {
        "none" | "off" => Some(Effort::Off),
        "minimal" => Some(Effort::Minimal),
        "low" => Some(Effort::Low),
        "medium" => Some(Effort::Medium),
        "high" => Some(Effort::High),
        "xhigh" => Some(Effort::Xhigh),
        "max" => Some(Effort::Max),
        _ => None,
    }
}

fn string(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).and_then(string_value)
}

pub(super) fn string_value(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// The names a listing's list holds, trimmed and lower-cased; `None` where
/// the field is not a list, or is a list holding items none of which is a
/// name (`[null]`, `[" "]`), which is malformed and says nothing. A blank
/// item is no name and is left out. An empty list is kept:
/// `supported_parameters: []` says the model takes none, tools among them.
fn strings(value: Option<&Value>) -> Option<Vec<String>> {
    let items = value.and_then(Value::as_array)?;
    let names: Vec<String> = items
        .iter()
        .filter_map(Value::as_str)
        .map(|item| item.trim().to_ascii_lowercase())
        .filter(|name| !name.is_empty())
        .collect();
    (items.is_empty() || !names.is_empty()).then_some(names)
}

/// The modalities a listing's list names; `None` where [`strings`] reads
/// nothing or the list is empty, since every model takes something in and
/// gives something back, so an empty list cannot be its account.
fn modality_names(value: Option<&Value>) -> Option<Vec<String>> {
    strings(value).filter(|names| !names.is_empty())
}

fn tokens(value: Option<&Value>) -> Option<u32> {
    value
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use swage_protocol::client::settings::{
        EffortParameters, ParameterPlacement, ReasoningReplay, RequestParameter,
    };

    fn only(body: Value) -> DiscoveredModel {
        let mut models = read_listing(&body).expect("a listing");
        assert_eq!(models.len(), 1, "{models:?}");
        models.remove(0)
    }

    fn in_template(key: &str) -> RequestParameter {
        RequestParameter {
            key: key.to_owned(),
            placement: ParameterPlacement::ChatTemplateKwargs,
        }
    }

    #[test]
    fn plain_fields_give_the_name_and_context_and_nothing_else() {
        let model = only(json!({"data": [
            {"id": "m", "name": "Model M", "context_length": 8192}
        ]}));
        assert_eq!(
            model.listed,
            ListedCapabilities {
                name: Some("Model M".into()),
                context_window: Some(8192),
                ..Default::default()
            }
        );
        let vllm = only(json!({"data": [{"id": "v", "max_model_len": 32768}]}));
        assert_eq!(vllm.listed.context_window, Some(32768));
        assert_eq!(vllm.listed.name, None);
        let window = only(json!({"data": [{"id": "w", "context_window": 1024}]}));
        assert_eq!(window.listed.context_window, Some(1024));
        // An entry without an id is skipped beside one that has one.
        assert_eq!(
            read_listing(&json!({"data": [{"name": "no id"}, {"id": "named"}]}))
                .map(|models| models.into_iter().map(|model| model.id).collect::<Vec<_>>()),
            Some(vec!["named".to_owned()])
        );
        // A body with no list of models says nothing about which are
        // present, unlike an empty list, and nor does a list whose entries
        // name no model.
        assert_eq!(read_listing(&json!({"data": []})), Some(Vec::new()));
        assert_eq!(read_listing(&json!({"error": "busy"})), None);
        assert_eq!(read_listing(&json!({"data": {}})), None);
        assert_eq!(read_listing(&json!({"data": [{}]})), None);
        assert_eq!(
            read_listing(&json!({"data": [{"name": "no id"}, {"id": 7}]})),
            None
        );
        assert_eq!(
            read_listing(&json!({"data": [{"id": ""}, {"id": "  "}]})),
            None
        );
    }

    #[test]
    fn a_listing_switch_supplies_no_default_to_named_levels() {
        let model = only(json!({"data": [{
            "id": "reasoner",
            "reasoning": {
                "default_enabled": true,
                "supported_efforts": ["low", "medium", "high"]
            }
        }]}));
        assert!(matches!(
            model.listed.effort,
            Some(EffortCapability::Levels { .. })
        ));
        assert_eq!(model.listed.default_effort, None);
    }

    /// A block in Swage's own words states what no other format has a
    /// place for, and stands over what the entry says elsewhere.
    #[test]
    fn a_swage_block_states_what_a_model_can_do_in_swages_own_words() {
        let model = only(json!({"data": [{
            "id": "local", "context_length": 8192,
            "supported_parameters": ["tools"],
            "swage": {
                "name": "Local", "context_window": 262_144, "output_limit": 32768,
                "reads_images": true, "supports_tools": false, "reasons": true,
                "effort": {"control": "levels", "levels": ["low", "medium", "xhigh"], "can_disable": true},
                "default_effort": "medium",
                "effort_parameters": {
                    "level": {"key": "reasoning_effort", "placement": "chat_template_kwargs"},
                    "switch": {"key": "enable_thinking", "placement": "chat_template_kwargs"}
                },
                "reasoning_replay": "every_request",
                "effort_change_costs_cache": true,
                "answers_chat": true
            }
        }]}));
        assert_eq!(
            model.listed,
            ListedCapabilities {
                name: Some("Local".into()),
                context_window: Some(262_144),
                output_limit: Some(32768),
                reads_images: Some(true),
                supports_tools: Some(false),
                several_tool_calls: None,
                effort: Some(EffortCapability::Levels {
                    levels: vec![Effort::Low, Effort::Medium, Effort::Xhigh],
                    can_disable: true,
                }),
                default_effort: Some(Effort::Medium),
                effort_parameters: Some(EffortParameters {
                    level: Some(in_template("reasoning_effort")),
                    switch: Some(in_template("enable_thinking")),
                    off_level: None,
                }),
                reasoning_replay: Some(ReasoningReplay::EveryRequest),
                reasons: Some(true),
                answers_chat: Some(true),
                effort_change_costs_cache: Some(true),
            }
        );

        // What the block leaves unsaid, the entry's other fields still say.
        let partial = only(json!({"data": [{
            "id": "p", "context_length": 8192, "supported_parameters": ["tools"],
            "swage": {"effort": {"control": "switch"}}
        }]}));
        assert_eq!(partial.listed.context_window, Some(8192));
        assert_eq!(partial.listed.supports_tools, Some(true));
        assert_eq!(partial.listed.effort, Some(EffortCapability::Switch));

        // A block that says the model takes no effort is not overridden by
        // another field saying it reasons.
        let none = only(json!({"data": [{
            "id": "n", "supported_features": ["reasoning"],
            "swage": {"reasons": false, "effort": {"control": "none"}}
        }]}));
        assert_eq!(none.listed.effort, Some(EffortCapability::None));
        assert_eq!(none.listed.reasons, Some(false));
    }

    /// What Swage cannot honour as written is left unset: a field not in
    /// Swage's shape for it, a default the levels do not serve, a field
    /// that would overwrite one the request writes for itself. The rest of
    /// a block is still read beside a field that is left unset.
    #[test]
    fn a_listing_value_that_cannot_be_honoured_is_left_unset() {
        let model = only(json!({"data": [{"id": "x", "swage": {
            "effort": {"control": "levels", "levels": ["fast", "deep"], "can_disable": false},
            "reasoning_replay": "sometimes",
            "context_window": "large",
            "default_effort": "high",
            "supports_tools": true
        }}]}));
        assert_eq!(model.listed.effort, None);
        assert_eq!(model.listed.reasoning_replay, None);
        assert_eq!(model.listed.context_window, None);
        assert_eq!(model.listed.default_effort, Some(Effort::High));
        assert_eq!(model.listed.supports_tools, Some(true));

        let unserved_default = only(json!({"data": [{"id": "y", "swage": {
            "effort": {"control": "levels", "levels": ["low"], "can_disable": false},
            "default_effort": "high"
        }}]}));
        assert_eq!(unserved_default.listed.default_effort, None);

        let clash = only(json!({"data": [{"id": "z", "swage": {
            "effort_parameters": {"level": {"key": "messages", "placement": "body"}}
        }}]}));
        assert_eq!(clash.listed.effort_parameters, None);

        // A block that is not an object says nothing.
        for block in [json!("fast"), json!(["reasons"]), json!(null)] {
            let model = only(json!({"data": [{"id": "w", "swage": block}]}));
            assert!(model.listed.is_empty(), "{block}");
        }
    }

    #[test]
    fn unusable_block_answers_leave_native_answers_available() {
        for effort in [
            json!(null),
            json!({"control": "levels", "levels": [], "can_disable": false}),
            json!({"control": "levels", "levels": ["low"], "can_disable": false}),
        ] {
            let model = only(json!({"data": [{
                "id": "x", "name": "Native",
                "top_provider": {"context_length": 8192, "max_completion_tokens": 512},
                "reasoning": {"supported_efforts": ["low"], "default_effort": "low", "mandatory": true},
                "swage": {"name": "  ", "context_window": 0, "output_limit": 0, "effort": effort,
                         "default_effort": "high", "supports_tools": false}
            }]}));
            assert_eq!(model.listed.name.as_deref(), Some("Native"));
            assert_eq!(model.listed.context_window, Some(8192));
            assert_eq!(model.listed.output_limit, Some(512));
            assert_eq!(
                model.listed.effort,
                Some(EffortCapability::Levels {
                    levels: vec![Effort::Low],
                    can_disable: false
                })
            );
            assert_eq!(model.listed.default_effort, Some(Effort::Low));
            assert_eq!(model.listed.supports_tools, Some(false));
        }
    }

    #[test]
    fn an_explicit_off_survives_without_named_levels_unless_reasoning_is_mandatory() {
        for (mandatory, expected) in [
            (true, EffortCapability::None),
            (false, EffortCapability::OffOnly),
        ] {
            let model = only(
                json!({"data":[{"id":"m","supported_parameters":["reasoning"],
                "reasoning":{"mandatory":mandatory,"supported_efforts":["none","unknown"]}}]}),
            );
            assert_eq!(model.listed.effort, Some(expected));
        }
    }

    #[test]
    fn supported_efforts_accepts_comma_separated_names() {
        let model = only(json!({"data": [{"id": "x", "reasoning": {
            "supported_efforts": "low, HIGH, low, unknown"
        }}]}));
        assert_eq!(
            model.listed.effort,
            Some(EffortCapability::Levels {
                levels: vec![Effort::Low, Effort::High],
                can_disable: true
            })
        );
    }

    /// llama-swap's own listing gives a model's capabilities in OpenRouter's
    /// shapes, which every llama-swap user's listing carries; the
    /// `meta.llamaswap` block beside them holds whatever metadata a person
    /// configured, and is not read.
    #[test]
    fn a_llama_swap_listing_is_read_from_its_openrouter_shapes_alone() {
        let model = only(json!({"data": [{
            "id": "qwen", "object": "model", "owned_by": "llama-swap", "name": "Qwen",
            "architecture": {
                "input_modalities": ["text", "image"], "output_modalities": ["text"],
                "modality": "text+image->text"
            },
            "supported_parameters": ["tools", "tool_choice", "reasoning", "reasoning_effort"],
            "context_length": 65536, "context_window": 65536,
            "reasoning": {"mandatory": false, "supported_efforts": ["low", "medium", "high"]},
            "meta": {
                "llamaswap": {
                    "type": "model", "reasoning": {"supported": true, "efforts": ["low", "medium", "high"]},
                    "context": 1, "tools": false, "reasoning_key": "reasoning_strength"
                },
                "n_ctx": 65536
            }
        }]}));
        assert_eq!(
            model.listed,
            ListedCapabilities {
                name: Some("Qwen".into()),
                context_window: Some(65536),
                reads_images: Some(true),
                supports_tools: Some(true),
                effort: Some(EffortCapability::Levels {
                    levels: vec![Effort::Low, Effort::Medium, Effort::High],
                    can_disable: true,
                }),
                reasons: Some(true),
                ..ListedCapabilities::default()
            }
        );
    }

    #[test]
    fn a_listing_that_says_a_model_reasons_without_levels_gives_it_a_switch() {
        for entry in [
            // Chutes
            json!({"id": "c", "supported_features": ["json_mode", "reasoning"]}),
            // Phala
            json!({"id": "p", "reasoning": {"default_enabled": false}}),
            // OpenRouter without named efforts
            json!({"id": "o", "supported_parameters": ["tools", "reasoning"]}),
        ] {
            let model = only(json!({"data": [entry]}));
            assert_eq!(
                model.listed.effort,
                Some(EffortCapability::Switch),
                "{model:?}"
            );
            assert_eq!(model.listed.reasons, Some(true), "{model:?}");
        }
        // A switch the listing starts on or off has that as its default.
        for (enabled, default) in [(false, Effort::Off), (true, Effort::SWITCH_ON)] {
            let model =
                only(json!({"data": [{"id": "p", "reasoning": {"default_enabled": enabled}}]}));
            assert_eq!(model.listed.default_effort, Some(default));
        }
        let unsaid = only(json!({"data": [{"id": "c", "supported_features": ["reasoning"]}]}));
        assert_eq!(unsaid.listed.default_effort, None);
        // Mandatory reasoning with no levels is no control at all, so an
        // adapter's documented levels, `off` among them, do not stand in.
        for id in ["o3", "openai/gpt-5", "m"] {
            for entry in [
                json!({"id": id, "supported_parameters": ["reasoning"], "reasoning": {"mandatory": true}}),
                json!({"id": id, "reasoning": {"mandatory": true}}),
            ] {
                let mandatory = only(json!({"data": [entry]}));
                assert_eq!(mandatory.listed.effort, Some(EffortCapability::None));
                assert_eq!(mandatory.listed.reasons, Some(true));
                for protocol in [
                    swage_config::Protocol::OpenRouter,
                    swage_config::Protocol::OpenAi,
                ] {
                    assert_eq!(
                        protocol.served_effort_capability(
                            id,
                            mandatory.listed.effort.clone(),
                            None
                        ),
                        EffortCapability::None,
                        "{protocol:?} {id}"
                    );
                }
            }
        }
        // Named levels stand over the switch.
        let named = only(json!({"data": [{
            "id": "n", "supported_parameters": ["reasoning"],
            "reasoning": {"supported_efforts": ["low", "high"]}
        }]}));
        assert!(matches!(
            named.listed.effort,
            Some(EffortCapability::Levels { .. })
        ));
        assert!(
            only(json!({"data": [{"id": "q"}]}))
                .listed
                .reasons
                .is_none()
        );
    }

    #[test]
    fn a_listing_that_marks_a_model_as_not_answering_chat_is_read_whatever_its_shape() {
        let answers = |entry: Value| only(json!({"data": [entry]})).listed.answers_chat;
        // Swage's own block.
        assert_eq!(
            answers(json!({"id": "asr", "swage": {"answers_chat": false}})),
            Some(false)
        );
        // A speech recogniser takes no text in.
        assert_eq!(
            answers(
                json!({"id": "asr", "architecture": {"input_modalities": ["audio"], "output_modalities": ["text"]}})
            ),
            Some(false)
        );
        // A word that names no kind says nothing.
        assert_eq!(answers(json!({"id": "plain", "type": "model"})), None);
        // OpenRouter's architecture, as an output list or a modality string.
        assert_eq!(
            answers(
                json!({"id": "e", "architecture": {"input_modalities": ["text"], "output_modalities": ["embeddings"]}})
            ),
            Some(false)
        );
        assert_eq!(
            answers(json!({"id": "m", "architecture": {"modality": "text->embedding"}})),
            Some(false)
        );
        assert_eq!(
            answers(json!({"id": "t", "architecture": {"modality": "text+image->text"}})),
            None
        );
        // A modality list holding no name says nothing, on either side,
        // and a blank name beside a real one is left out.
        for architecture in [
            json!({"output_modalities": [null]}),
            json!({"input_modalities": [null, 3]}),
            json!({"input_modalities": [], "output_modalities": []}),
            json!({"input_modalities": ["", " "], "output_modalities": ["  "]}),
            json!({"modality": " -> "}),
            json!({"modality": "+->+"}),
        ] {
            let model = only(json!({"data": [{"id": "x", "architecture": architecture}]}));
            assert_eq!(model.listed.answers_chat, None, "{architecture}");
            assert_eq!(model.listed.reads_images, None, "{architecture}");
        }
        assert_eq!(
            answers(json!({"id": "a", "architecture": {"output_modalities": ["", "text"]}})),
            None
        );
        // A list of parameters that is empty says the model takes none,
        // tools among them; one holding no string says nothing.
        let none = only(json!({"data": [{"id": "n", "supported_parameters": []}]}));
        assert_eq!(none.listed.supports_tools, Some(false));
        let malformed = only(json!({"data": [{"id": "m", "supported_parameters": [null]}]}));
        assert_eq!(malformed.listed.supports_tools, None);
        let blank = only(json!({"data": [{"id": "b", "supported_parameters": [" "]}]}));
        assert_eq!(blank.listed.supports_tools, None);
        assert_eq!(blank.listed.reasons, None);
        // A server naming each model's kind under `type`.
        assert_eq!(answers(json!({"id": "r", "type": "rerank"})), Some(false));
        assert_eq!(answers(json!({"id": "c", "type": "chat"})), Some(true));
    }

    #[test]
    fn an_openrouter_entry_declares_modalities_tools_limits_and_efforts() {
        let model = only(json!({"data": [{
            "id": "vendor/model", "name": "Vendor: Model", "context_length": 128_000,
            "architecture": {"input_modalities": ["text", "image", "file"], "output_modalities": ["text"]},
            "top_provider": {"context_length": 64000, "max_completion_tokens": 16384},
            "supported_parameters": ["max_tokens", "tools", "tool_choice", "parallel_tool_calls", "reasoning"],
            "reasoning": {"mandatory": false, "supported_efforts": ["low", "high"], "default_effort": "high"}
        }]}));
        assert_eq!(
            model.listed,
            ListedCapabilities {
                name: Some("Vendor: Model".into()),
                // The serving provider's limit is the one a request meets.
                context_window: Some(64000),
                output_limit: Some(16384),
                reads_images: Some(true),
                supports_tools: Some(true),
                several_tool_calls: Some(true),
                effort: Some(EffortCapability::Levels {
                    levels: vec![Effort::Low, Effort::High],
                    can_disable: true,
                }),
                default_effort: Some(Effort::High),
                effort_parameters: None,
                reasoning_replay: None,
                // `supported_parameters` names `reasoning`.
                reasons: Some(true),
                answers_chat: None,
                effort_change_costs_cache: None,
            }
        );

        let text_no_tools = only(json!({"data": [{
            "id": "t", "architecture": {"input_modalities": ["text"]},
            "supported_parameters": ["max_tokens"],
            "reasoning": {"mandatory": true, "supported_efforts": ["high"]}
        }]}));
        assert_eq!(text_no_tools.listed.reads_images, Some(false));
        assert_eq!(text_no_tools.listed.supports_tools, Some(false));
        assert_eq!(
            text_no_tools.listed.effort,
            Some(EffortCapability::Levels {
                levels: vec![Effort::High],
                can_disable: false,
            })
        );

        // Reasoning can be switched off unless it is said to be mandatory,
        // whether or not the efforts name `none`.
        let unsaid = only(json!({"data": [{
            "id": "u", "reasoning": {"supported_efforts": ["low", "high"]}
        }]}));
        assert_eq!(
            unsaid.listed.effort,
            Some(EffortCapability::Levels {
                levels: vec![Effort::Low, Effort::High],
                can_disable: true,
            })
        );
        let mandatory = only(json!({"data": [{
            "id": "m", "reasoning": {"mandatory": true, "supported_efforts": ["none", "low"]}
        }]}));
        assert_eq!(
            mandatory.listed.effort,
            Some(EffortCapability::Levels {
                levels: vec![Effort::Low],
                can_disable: false,
            })
        );
    }
}
