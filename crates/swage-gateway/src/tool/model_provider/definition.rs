use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;

pub(super) const DESCRIPTION: &str = "List the model providers this installation is configured with and the models under each, \
     or change one model's settings. These include its reasoning control and default effort, \
     how far its earlier reasoning is sent back to it, whether it takes reasoning a plugin \
     supplies, whether its provider drops reasoning from earlier replies, whether a change \
     of effort loses its provider's prompt cache, whether it reads images, whether it takes \
     tools, whether it can make several tool calls in one reply, and whether it is the \
     installation's default model or its Light work model.\n\n\
     `list` returns every provider under its id with its display name, protocol, endpoint and \
     whether a credential is stored for it, and under each provider its models: every model the \
     person has set up on it and every model named by the provider's own model listing, which \
     is what its endpoint reports it serves, less any the listing says cannot hold a \
     conversation, such as an embedding model. Models the person has switched off are among them. \
     Each model is given under its id in the catalogue, with the provider's own name for it \
     (`model_id`), its aliases, `capabilities`, which holds the settings made for the model \
     itself, and `offered`, which is false for a model the person has switched off and true for \
     every other. A switched-off model keeps everything set on it and is offered nowhere a \
     model is chosen: not for a session, not to an agent definition or a workflow call that \
     names it, and not as the installation's default model or its Light work model. \
     `model_list` leaves it out. \
     Each answer has a `_source` field. A saved override (`model`) takes precedence over \
     what Swage found. Clearing it restores the answer from the provider's model listing \
     (`listing`), a check of the model (`check`) or the protocol's default (`protocol_default`) \
     where applicable. `not_known` means a check was inconclusive. Any value beside it is \
     a fallback, so the capability remains unknown. Where no source gives an answer, both the \
     value and its source are null. \
     Alongside `context_window` and `output_limit`, both `list` and `update` give \
     `several_tool_calls` and `several_tool_calls_source` for the ability to make several calls \
     in one reply, and `effort` and `effort_source` for the reasoning control in force. \
     Read these fields for the current answers and `capabilities` for the saved overrides. \
     `default_effort` gives the starting effort and `reasoning_replay` says how far earlier \
     reasoning is sent back. The boolean fields are \
     `accepts_supplied_reasoning`, whether the model takes reasoning it did not produce, \
     which a plugin can put on an assistant message; `drops_earlier_reasoning`, whether its \
     provider drops reasoning from replies before the latest user message; \
     `effort_change_costs_cache`, whether a request to the model at a different effort from the \
     request before it loses the provider's prompt cache, where `protocol_default` goes by \
     which model it is as well as by its provider's `protocol`; `reads_images`, whether it \
     reads images; and `supports_tools`, whether it takes tools. `output_limit` alone \
     can also have source `provider`. The endpoint has stated the limit by \
     refusing a request that asked for more output than it allows, and that limit is the one a \
     request to the model now carries. It is given where neither the model's settings nor the \
     listing sets a limit, and stands in place of the higher figure `protocol_default` would \
     give, or of none. No setting holds it and it is not saved. The gateway keeps it only until \
     it next sets up its connections to the providers, which it does when it restarts, when a \
     change to Settings is saved, and when a provider's stored credential or its listing \
     changes. An `update` by this tool is a saved change, so its own result, like `list` \
     afterwards, gives the `protocol_default` figure, or null, in place of a limit that was \
     listed as `provider` before it. The endpoint's limit is then as it was, and only the \
     gateway's note of it has gone: the endpoint states it again when a request next asks it \
     for more. \
     Reasoning cannot be \
     sent back through, and images cannot be carried by, a provider whose `protocol` is \
     `codex`, `antigravity`, `claude-subscription` or `plugin`: every model on one is listed as `off` and as reading no images, from \
     `protocol_default`, and no call changes that. A model the provider's listing no longer \
     names carries `missing_from_listing: true` and keeps what the listing last declared. \
     `list` also names the two models the installation has chosen. `default_model` is the \
     installation's default model: the one a new conversation opens on, unless the person or \
     its agent's definition picks another, and the one work that belongs to no conversation \
     runs on, such as a message sent to an agent from outside any conversation. It decides \
     nothing else: a conversation keeps the model it is on, and the work it sets going, such \
     as an agent it delegates to, runs on that model too. `light_model` is the installation's \
     Light work model, null where the person has chosen none: the one work marked light runs \
     on, in place of the model it would otherwise run on. Work is light where an agent \
     definition marks the agent's delegated work so and where a `delegate` call marks its \
     task so, and a workflow's check on whether events sent to it should wake it is light \
     where it names no model. A workflow's model role marked `lightWork` is light where the \
     run names no model for it and the role gives no `defaultModel`. Work for which a model \
     is named, by an agent definition or a task definition, runs on that model whether or not \
     it is marked. With no Light work model chosen, light work runs as unmarked work \
     does, on its conversation's model, or on the default model where it belongs to no \
     conversation, and is never refused for want of one. A topic whose own configuration \
     names a default model or a Light work model overrides the installation's for its \
     conversations; this tool neither shows nor changes a topic's own, and `topic`'s \
     `list_topics` gives the model each topic's conversations open on by default. No provider is a default in its own \
     right: a conversation on the installation's default model is served by the provider that \
     model belongs to.\n\n\
     `update` can change several settings for one model in one call. Omit a setting to leave \
     it unchanged. For `several_tool_calls` or `effort`, null clears that override. \
     The result gives `capabilities` and the answers and sources as in `list`, plus \
     the installation's `default_model` and `light_model` after the change. \
     If any change is refused, the whole update fails. \
     On the four protocols above, Swage refuses `reasoning_replay` even when null, and \
     refuses `reads_images` set to true. For a switched-off model it refuses `make_default` \
     and `make_light_work` set to true. Only the person can switch the model back on in \
     Settings. Other settings can still be changed. \
     You can declare the control the model accepts with `effort` and set `default_effort` \
     in the same call. Setting or changing a default level requires a usable control. \
     Declaring `control` as `none` conflicts with a default saved on the model. To declare \
     no control and clear that default together, include `default_effort` set to null. \
     The result gives `default_effort` as it applies to a turn, including any adjustment to a \
     supported level. If the provider stops offering a control, a saved default can remain. \
     A null `default_effort` with source `model` or `listing` means that default is not sent. \
     A null source means there is no default. Only a `switch` carries \
     `effort_switches_reasoning: true`. A request for `off` switches reasoning off \
     and any other level switches it on at a depth the model chooses. With `off_only`, \
     an explicit `off` disables reasoning. On Anthropic this sets `thinking.type` to `disabled`. \
     Swage omits any other requested level, leaving reasoning to the model's own default.\n\n\
     It applies when the person asks which providers or models are configured, or asks for one \
     of these settings to be changed. A request to make a provider the default is a request for \
     one of its models to become the installation's default model; where the provider serves \
     more than one and the person has not said which, ask them. A request for a second model \
     to take the simpler work, beside the one conversations run on, is a request for a Light \
     work model, which `make_light_work` sets. To correct what reasoning settings the model accepts, use \
     `effort`. To choose how much reasoning to request by default, use `default_effort`. \
     `reasoning_replay` governs only what is done with reasoning \
     the model has already produced, and is the one to change when a provider refuses or \
     mishandles requests that carry that reasoning, or when a model that reasons is not getting \
     its reasoning back. `accepts_supplied_reasoning` governs reasoning the model did not \
     produce, which is in a request only where an installed plugin put it there, and is the one \
     to change when the person says a model's endpoint takes such reasoning and it is being \
     left out, or that the endpoint refuses requests that carry it. `drops_earlier_reasoning` \
     neither sends nor withholds anything: it is what a plugin is told about the provider, and \
     is the one to change when the listed answer is wrong about whether the provider keeps \
     reasoning from before the latest user message. `effort_change_costs_cache` likewise sends \
     and withholds nothing: it settles whether the person is asked before the effort of a \
     session on the model is changed part-way through, and what `session_effort` says such a \
     change costs, and is the one to change when the listed answer is wrong about whether the \
     provider's prompt cache outlasts a change of effort. `reads_images` is the one to change when \
     the person says a model reads no images, or that images sent to it are refused, or that a \
     model listed as reading none does read them. `supports_tools` is the one to change when \
     the person says a model's endpoint refuses requests that offer tools, or that a model \
     listed as taking none does take them: a turn on a model that takes no tools runs with none \
     offered. `several_tool_calls` records what the model can do when allowed. It leaves \
     the number of tool calls allowed in a reply unchanged. \
     For the model ids an agent definition or a workflow call may name, and the effort \
     levels each model is served at, use `model_list`; to give one agent its own model, or to \
     mark the work delegated to it as light, use `agent_definition`; to read or change the \
     effort of this session alone, use \
     `session_effort`.\n\n\
     An `update` changes Settings for the whole installation, not only this session. It is in \
     force for turns that start after it: a session keeps a model or an effort chosen for it, \
     so that a new default model reaches only conversations opened after the change and a \
     new Light work model only light work started after it, \
     while a change to `effort`, `instruction_layout`, `reasoning_replay`, `accepts_supplied_reasoning`, \
     `drops_earlier_reasoning`, `reads_images` or `supports_tools` reaches every session on the \
     model from its next turn, and a change to `effort_change_costs_cache` governs every change \
     of effort made after it. It is written to \
     the audit trail against the calling session and the provider, naming each setting it \
     changed with the value before and after. The person sees the new value in Settings. Adding \
     or removing a provider or a model, switching a model on or off, changing an endpoint and \
     storing a credential are done by the person in Settings: this tool neither returns nor \
     accepts a credential.";

pub(super) const SEVERAL_TOOL_CALLS_DESCRIPTION: &str = "For update, true if the model can make \
     several tool calls in one reply when allowed, false if it cannot. This records a \
     capability only. It leaves `supports_tools` and the turn's permissions unchanged. \
     Null clears the override. Omit to keep it.";

pub(super) const EFFORT_DESCRIPTION: &str = "For update, declare the reasoning control the model \
     accepts on this provider. Give an object with `control` set to `levels` for named \
     effort levels or `budget` for a token range. Both require `can_disable`, true if the \
     model can switch reasoning off. For `levels`, include a non-empty `levels` array of \
     all accepted levels, each once, drawn from `minimal`, `low`, `medium`, `high`, `xhigh` \
     and `max`. Express `off` through `can_disable`. For `budget`, include `min_tokens` and \
     `max_tokens`, non-negative integers with the minimum no greater than the maximum. \
     Where the model takes neither levels nor a budget, give only `control`. Use `switch` \
     if Swage can turn reasoning both on and off, `off_only` if it can only turn reasoning \
     off, and `none` if it can do neither. \
     Null clears the override. Omit to keep it. `default_effort` chooses the starting effort. \
     Swage refuses controls the provider cannot carry. A switch that depends on the \
     listing for its request field works only once the listing names that field.";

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
                "description": "Use list alone to read every provider and its models, including switched-off models, and the installation's default and Light work models. For update, give `provider`, `model` and at least one setting. You can change `effort`, `default_effort`, `instruction_layout`, `reasoning_replay`, `accepts_supplied_reasoning`, `drops_earlier_reasoning`, `effort_change_costs_cache`, `reads_images`, `supports_tools`, `several_tool_calls`, `make_default` or `make_light_work`. If any change is refused, none is applied."
            },
            "provider": {
                "type": "string",
                "description": "For update, the id of the provider that serves the model, as list returns it, not its display name."
            },
            "model": {
                "type": "string",
                "description": "For update, the catalogue id of the model the change applies to, as list returns it under that provider."
            },
            "default_effort": {
                "type": ["string", "null"],
                "enum": ["off", "minimal", "low", "medium", "high", "xhigh", "max", null],
                "description": "For update, choose the starting effort for sessions on this model that have no effort of their own. Use `effort` to declare the control the model accepts. `model_list` shows which levels it serves as requested. If the control after the update is `off_only`, Swage refuses a new default other than `off`. With `switch`, `off` turns reasoning off and every other level turns it on at the model's own depth. With named levels or a budget, an unsupported level falls back to the next lower reasoning level or, failing that, the lowest. Only an explicit `off` can turn reasoning off. An empty list means the model takes no effort setting and Swage refuses any new default. Null clears the model's default. The provider's listed default then applies where supported. A listed on/off default applies only to a switch. With no default or session choice, requests carry no effort setting."
            },
            "instruction_layout": {
                "type": ["string", "null"],
                "enum": ["auto", "single_system", "in_user_message", null],
                "description": "How Chat Completions sends this model its instructions. auto sends separate system messages and combines them if the server refuses several. single_system always combines them in one system message. in_user_message puts them before the conversation in a user message for templates without a system role. Null clears the setting. The layout in force is null on other APIs."
            },
            "reasoning_replay": {
                "type": ["string", "null"],
                "enum": ["off", "tool_rounds", "every_request", null],
                "description": "For update: how far the model's earlier reasoning is sent back to it on later requests of the same conversation, which many current models that reason before they answer rely on. Give it only for a model on a provider whose `protocol`, as list returns it, is none of `codex`, `antigravity`, `claude-subscription` and `plugin`: reasoning cannot be sent back through those four, every model on one is `off`, and an update that carries this argument for such a model is refused whatever the value, null included, with nothing else in the call applied. `every_request` sends it back on the requests that follow a tool result and on every later turn. `tool_rounds` sends it back only within the turn that produced it, on the requests that follow that turn's tool results, and suits a provider that wants earlier turns' reasoning left out. `off` never sends it back, and suits a provider that rejects it. Null clears the model's own setting, so that what its provider's listing declares applies, else its provider's default, `every_request`; the result names the value then in force and its source. Reasoning goes back only to the model and provider that produced it, in the form that provider returned it, so this sets how far back it reaches and not its form, and what is sent back takes up room in each request that carries it. OpenAI's Responses API, which every model on an `openai-responses` provider uses and a model on an `openai` provider may use, returns reasoning for sending back only when a request asks for it: under the default the gateway asks only for a model it recognises as one that reasons or one with an effort set, while `tool_rounds` or `every_request` set here asks for any model, and `off` for none."
            },
            "accepts_supplied_reasoning": {
                "type": ["boolean", "null"],
                "description": "For update: whether the model takes reasoning it did not produce. An installed plugin can put reasoning on an assistant message before a request is sent, reasoning the plugin wrote or another model produced. True sends that reasoning to this model in its provider's own form. False leaves it out of the request and records, beside the request, that it was left out and why. The model's own earlier reasoning is not affected: `reasoning_replay` governs that. Null clears the model's own answer, so that false applies where its provider's listing says the model does not reason, else what a check of the model found, else the default for its provider's `protocol`; the result names the answer then in force and its source. No protocol refuses this argument, though a model on a `codex`, `antigravity` or `claude-subscription` provider is sent no supplied reasoning whatever the answer. Most providers take reasoning back only in the form their own model returned it, which is why most protocols default to false: give true where the person says this model's endpoint takes reasoning written elsewhere, since an endpoint sent reasoning it does not take can refuse the request, and false where an endpoint refuses requests that carry it."
            },
            "drops_earlier_reasoning": {
                "type": ["boolean", "null"],
                "description": "For update: whether the model's provider drops reasoning from replies before the latest user message, so that the model no longer sees it. True says the provider drops it, false that the provider keeps it. This records a fact about the provider and changes nothing in what is sent: a plugin reads the answer to decide whether to supply that reasoning again, and what it supplies reaches the model only where `accepts_supplied_reasoning` is true. Null clears the model's own answer, so that what a check of the model found applies, else the default for its provider's `protocol`; the result names the answer then in force and its source. Where what a provider keeps is not known, that default is true. No protocol refuses this argument. Give a value where the person says the provider behaves otherwise than the listed answer."
            },
            "effort_change_costs_cache": {
                "type": ["boolean", "null"],
                "description": "For update: whether a request to the model at a different reasoning effort from the request before it loses the provider's prompt cache, so that the request pays for the whole conversation again where it would have read most of it from the cache. True says the cache is lost, false that it is kept. This records a fact about the provider and changes nothing in what is sent: where the answer is true, the person is asked before the effort of a session on the model is changed part-way through, and `session_effort` reports such a change as one that costs the cache. Null clears the model's own answer, so that the default for the model applies; the result names the answer then in force and its source. That default is true for a Claude model on any provider, since a Claude model reads Anthropic's prompt cache wherever it is served and that cache keeps nothing across a change to a request's thinking settings, and false for every other model. No protocol refuses this argument. Give a value where the person says the provider behaves otherwise than the listed answer."
            },
            "reads_images": {
                "type": ["boolean", "null"],
                "description": "For update: whether the model reads images. True sends it the images a person attaches and the images a tool returns with its result. False refuses an image a person attaches before the turn starts, and gives the model a tool result's images only as the text naming where each is saved. Null clears the model's own answer, so that what its provider's listing declares applies, else what a check of the model found, else the default for its provider's `protocol`: true wherever the provider can carry images. Give false where the person says the model is text only or its endpoint refuses requests that carry images. True is refused for a model on a provider whose `protocol` is `codex`, `antigravity`, `claude-subscription` or `plugin`, which cannot carry images, with nothing else in the call applied."
            },
            "supports_tools": {
                "type": ["boolean", "null"],
                "description": "For update: whether the model takes tools. True offers it the tools its agent has. False offers it none: its turns run without tools, and the turn's record says they were withheld and why. Null clears the model's own answer, so that what its provider's listing declares applies, else what a check of the model found, else true. Give false where the person says the model's endpoint refuses requests that offer tools or the model cannot call them; no protocol refuses this argument."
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
                "description": "For update: makes the model the installation's default model, so that a new conversation opens on it unless the person or its agent's definition picks another, and work that belongs to no conversation runs on it, served by its provider, except in a topic whose own configuration names a model. A conversation already open keeps the model it is on, and so does the work it sets going. The model that was the default stops being it. The change takes effect at once, but Swage asks the person to keep it and puts the old default back after ten minutes unless they do, so tell them it is on trial until they say \"keep it\", and do not report it as settled. To move the default, call update on the model that should become it. It is refused, with nothing else in the call applied, for a model whose `offered` is false in list: a switched-off model cannot be the default until the person switches it back on in Settings."
            },
            "make_light_work": {
                "type": "boolean",
                "description": "For update: true makes the model the installation's Light work model, the one work marked light runs on in place of the model it would otherwise run on, except in a topic whose own configuration names one. The model that was the Light work model stops being it, and the default model stays as it is: the two are chosen separately, and one model can be both. False, given for the model that is the Light work model, leaves the installation with none, so that light work runs as unmarked work does; false for any other model changes nothing. The result gives the Light work model as it then stands in `light_model`, null where there is none. True is refused, with nothing else in the call applied, for a model whose `offered` is false in list: a switched-off model cannot be the Light work model until the person switches it back on in Settings."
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
