use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;
use swage_tool::tool::AboutOtherTools;

pub(super) const DESCRIPTION: &str = "List the model providers this installation is \
     configured with and the models under each, or change one model's settings. Use it \
     when the person asks which providers or models are configured, or wants a model's \
     settings changed: its reasoning control and default effort, how its reasoning is sent \
     back, whether it reads images or takes tools, or whether it is the default model or \
     the Light work model. The model ids and effort levels an agent definition or a \
     workflow call may name are `model_list`'s. Giving one agent its own model, or marking \
     its work as light, is `agent_definition`'s. This session's effort is \
     `session_effort`'s. Providers and models are not added, removed or switched on or off \
     here, nor endpoints or credentials changed: that is done in Settings. `settings` \
     makes those changes, and changes to several models in one call; for one configured \
     model, use this tool.\n\n\
     `list` gives each provider under its id, with its `protocol`, its endpoint and \
     whether a credential is stored, and under it the models the person set up and those \
     its own listing names, less any that cannot hold a conversation. Each model is under \
     its catalogue id. `offered` false marks one the person has switched off, which can be \
     chosen nowhere until they switch it on again. `missing_from_listing` marks one the \
     provider no longer names.\n\n\
     Each answer about a model, such as `reads_images`, is what is in force, and the \
     `_source` beside it says where it comes from. `model` is a setting saved on the \
     model, which wins, and `capabilities` holds those. The others are the provider's \
     `listing`, a `check` in which Swage asked the model, and `protocol_default`, for \
     models of its kind. `not_known` means that a check settled nothing, so the value is a \
     fallback. Null means that nothing answers. `output_limit` can also come from \
     `provider`: the endpoint refused a request for more output. The gateway keeps that \
     limit until it next sets up its connections, as any saved change makes it do, and \
     then learns it again.\n\n\
     A provider whose `protocol` is `codex`, `antigravity`, `claude-subscription` or \
     `plugin` carries no images and takes no reasoning back, and no setting changes that.\n\n\
     `default_model` is the model a new conversation opens on, unless the person or its \
     agent picks another, and that work outside any conversation runs on. No provider is a \
     default by itself: asked to make one the default, make one of its models the default, \
     and ask which where it serves several. `light_model` is the Light work model, or \
     null. Work marked light by an agent definition, a `delegate` call or a workflow runs \
     on it, unless a model is named for that work; with none chosen, it runs as any other \
     work does. A topic's own configuration can name either for its conversations, which \
     is not shown here: `topic`'s `list_topics` gives the model each topic opens on.\n\n\
     `update` changes the settings it is given for one model, all of them or none, across \
     the whole installation. They apply to turns that start afterwards. A conversation \
     keeps the model it is on and an effort chosen for it. The result gives the answers as \
     `list` does.";

/// The stretches of [`DESCRIPTION`] that are only about other tools.
pub(super) const ABOUT_OTHER_TOOLS: &[AboutOtherTools] = &[
    AboutOtherTools {
        tools: &["model_list"],
        text: " The model ids and effort levels an agent definition or a workflow call may \
            name are `model_list`'s.",
    },
    AboutOtherTools {
        tools: &["agent_definition"],
        text: " Giving one agent its own model, or marking its work as light, is \
            `agent_definition`'s.",
    },
    AboutOtherTools {
        tools: &["session_effort"],
        text: " This session's effort is `session_effort`'s.",
    },
    AboutOtherTools {
        tools: &["settings"],
        text: " `settings` makes those changes, and changes to several models in one call; \
            for one configured model, use this tool.",
    },
    AboutOtherTools {
        tools: &["topic"],
        text: ": `topic`'s `list_topics` gives the model each topic opens on",
    },
];

pub(super) const SEVERAL_TOOL_CALLS_DESCRIPTION: &str = "Whether the model can make several \
     tool calls in one reply. This records what it can do, and changes neither \
     `supports_tools` nor how many calls a reply is allowed.";

pub(super) const EFFORT_DESCRIPTION: &str = "The reasoning control the model accepts on this \
     provider, to correct what is listed. `default_effort` chooses how much to ask for. \
     `control` is `levels`, with every level it accepts in `levels`; `budget`, with \
     `min_tokens` and `max_tokens`; `switch`, where reasoning can only be turned on and \
     off; `off_only`, where it can only be turned off; or `none`. The first two also need \
     `can_disable`, which says whether reasoning can be turned off. `none` is refused \
     while a default effort is saved on the model, unless the call also gives \
     `default_effort` null. A control the provider cannot carry is refused, and a `switch` \
     works only where Swage knows the field that carries it, from the provider's listing \
     if need be.";

pub(super) const IGNORED: &[IgnoredArguments] = &[IgnoredArguments {
    action: "list",
    arguments: &[
        "provider",
        "model",
        "default_effort",
        "instruction_layout",
        "reasoning_replay",
        "accepts_supplied_reasoning",
        "drops_earlier_reasoning",
        "effort_change_costs_cache",
        "reads_images",
        "supports_tools",
        "several_tool_calls",
        "effort",
        "make_default",
        "make_light_work",
    ],
}];

pub(super) fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["list", "update"],
                "description": "`list` reads every provider and model, and takes nothing else. \
                    `update` needs `provider`, `model` and at least one setting. A setting left \
                    out stays as it is, and null clears one, so that the next source in line \
                    answers."
            },
            "provider": {
                "type": "string",
                "description": "For `update`: the provider's id in `list`, not its display name."
            },
            "model": {
                "type": "string",
                "description": "For `update`: the model's id in `list`, under that provider."
            },
            "default_effort": {
                "type": ["string", "null"],
                "enum": ["off", "minimal", "low", "medium", "high", "xhigh", "max", null],
                "description": "The starting effort for sessions on this model that have none of \
                    their own. With a `switch`, `off` turns reasoning off and any other level \
                    turns it on at the model's own depth. Otherwise a level the model does not \
                    serve falls back to the next lower one or, failing that, the lowest, and never \
                    to `off`. Refused where the model takes no effort setting, and for anything \
                    but `off` where its control is `off_only`. A null answer with a source means \
                    that a default is saved but cannot be sent."
            },
            "instruction_layout": {
                "type": ["string", "null"],
                "enum": ["auto", "single_system", "in_user_message", null],
                "description": "How Chat Completions sends this model its instructions. `auto` \
                    sends separate system messages, and combines them if the server refuses \
                    several. `single_system` always combines them. `in_user_message` puts them in \
                    a user message ahead of the conversation, for templates without a system role."
            },
            "reasoning_replay": {
                "type": ["string", "null"],
                "enum": ["off", "tool_rounds", "every_request", null],
                "description": "How far the model's earlier reasoning is sent back to it, which \
                    many models that reason rely on. Change it when a provider refuses or \
                    mishandles requests that carry reasoning, or a model is not getting its \
                    reasoning back. `every_request`, the usual default, sends it on every later \
                    request, `tool_rounds` only within the turn that produced it, and `off` never. \
                    On OpenAI's Responses API the default does so only for a model known to reason \
                    or with an effort set, and choosing either of the first two does so for any. \
                    Refused, null included, where the provider's `protocol` is `codex`, \
                    `antigravity`, `claude-subscription` or `plugin`."
            },
            "accepts_supplied_reasoning": {
                "type": ["boolean", "null"],
                "description": "Whether the model takes reasoning it did not produce, which is in \
                    a request only where an installed plugin put it there. True sends it, and \
                    false leaves it out and records why. Most providers take back only their own \
                    model's, so give true where the person says this endpoint takes reasoning \
                    written elsewhere, and false where it refuses requests that carry it. The \
                    model's own reasoning goes by `reasoning_replay`."
            },
            "drops_earlier_reasoning": {
                "type": ["boolean", "null"],
                "description": "Whether the provider drops reasoning from replies before the \
                    latest user message. This changes nothing that is sent: a plugin reads it to \
                    decide whether to supply that reasoning again. Set it where the person says \
                    the listed answer is wrong."
            },
            "effort_change_costs_cache": {
                "type": ["boolean", "null"],
                "description": "Whether a change of effort loses the provider's prompt cache, so \
                    that the next request pays for the whole conversation again. This changes \
                    nothing that is sent: where it is true, Swage asks the person before they \
                    change a session's effort part-way through. An agent's change of one is not \
                    held for that question, so the agent asks them first. The default is true for \
                    a Claude model on any provider and false for others. Set it where the person \
                    says the listed answer is wrong."
            },
            "reads_images": {
                "type": ["boolean", "null"],
                "description": "Whether the model reads images. False refuses an image the person \
                    attaches, and gives the model a tool's images only as the paths they are saved \
                    at. Set it where the person says the listed answer is wrong. True is refused \
                    where the provider's `protocol` is `codex`, `antigravity`, \
                    `claude-subscription` or `plugin`."
            },
            "supports_tools": {
                "type": ["boolean", "null"],
                "description": "Whether the model takes tools. False runs its turns with none \
                    offered, for an endpoint that refuses requests with tools or a model that \
                    cannot call them."
            },
            "several_tool_calls": {
                "type": ["boolean", "null"],
                "description": SEVERAL_TOOL_CALLS_DESCRIPTION
            },
            "effort": {
                "description": EFFORT_DESCRIPTION,
                "oneOf": [
                    {"type": "null"},
                    {"type": "object", "properties": {"control": {"enum": ["none", "switch", "off_only"]}},
                     "required": ["control"], "additionalProperties": false},
                    {"type": "object", "properties": {
                        "control": {"const": "levels"}, "can_disable": {"type": "boolean"},
                        "levels": {"type": "array", "minItems": 1, "uniqueItems": true,
                           "items": {"enum": ["minimal", "low", "medium", "high", "xhigh", "max"]}}
                     }, "required": ["control", "levels", "can_disable"], "additionalProperties": false},
                    {"type": "object", "properties": {
                        "control": {"const": "budget"}, "can_disable": {"type": "boolean"},
                        "min_tokens": {"type": "integer", "minimum": 0},
                        "max_tokens": {"type": "integer", "minimum": 0}
                     }, "required": ["control", "min_tokens", "max_tokens", "can_disable"], "additionalProperties": false}
                ]
            },
            "make_default": {
                "const": true,
                "description": "Makes this the installation's default model in place of the one \
                    that was. It is on trial: Swage puts the old one back after ten minutes unless \
                    the person says \"keep it\". Tell them so, and do not report it as settled. \
                    Refused for a model whose `offered` is false."
            },
            "make_light_work": {
                "type": "boolean",
                "description": "True makes this the Light work model in place of any other. The \
                    default model stays as it is, and one model can be both. False, on the Light \
                    work model, leaves the installation with none. True is refused for a model \
                    whose `offered` is false."
            }
        },
        "required": ["action"],
        "additionalProperties": false,
        "oneOf": [
            { "properties": { "action": { "const": "list" } }, "maxProperties": 1 },
            {
                "properties": { "action": { "const": "update" } },
                "required": ["provider", "model"],
                "anyOf": [
                    { "required": ["default_effort"] },
                    { "required": ["instruction_layout"] },
                    { "required": ["reasoning_replay"] },
                    { "required": ["accepts_supplied_reasoning"] },
                    { "required": ["drops_earlier_reasoning"] },
                    { "required": ["effort_change_costs_cache"] },
                    { "required": ["reads_images"] },
                    { "required": ["supports_tools"] },
                    { "required": ["several_tool_calls"] },
                    { "required": ["effort"] },
                    { "required": ["make_default"] },
                    { "required": ["make_light_work"] }
                ]
            }
        ]
    })
}
