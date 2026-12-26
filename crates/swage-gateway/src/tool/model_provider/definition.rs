use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;

pub(super) const DESCRIPTION: &str = "List the model providers this installation is configured with and the models under each, \
     or change one model's settings: its default reasoning effort, how far its earlier \
     reasoning is sent back to it, whether it takes reasoning a plugin supplies, whether its \
     provider drops reasoning from earlier replies, whether a change of effort loses its \
     provider's prompt cache, whether it reads images, whether it takes tools, and whether it \
     is the installation's default model or its Light work model.\n\n\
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
     `model_list` leaves it out. Each \
     model also carries what it is served with as things stand, each value beside a `_source` \
     field naming where it comes from: `model` where it was set for the model, `listing` where \
     the provider's own model listing declares it, and `protocol_default` where neither says \
     and the default for its provider's `protocol` applies. A setting made for the model always \
     wins over the listing, and clearing it returns the model to what the listing declares. \
     An answer Swage can find by sending the model a few requests has two more sources, which \
     stand where neither a setting nor the listing gives it: `check`, where those requests \
     found the answer, and `not_known`, where they could not tell. The value beside \
     `not_known` is the protocol's default, which requests go by until a check can tell; it \
     is not something Swage found. \
     These values are `context_window`, `output_limit` and `default_effort`, each null with a \
     null source where nothing gives one; `reasoning_replay`, how far its earlier reasoning is \
     sent back, in the values the argument of that name takes; and five answers, each true or \
     false: `accepts_supplied_reasoning`, whether the model takes reasoning it did not produce, \
     which a plugin can put on an assistant message; `drops_earlier_reasoning`, whether its \
     provider drops reasoning from replies before the latest user message; \
     `effort_change_costs_cache`, whether a request to the model at a different effort from the \
     request before it loses the provider's prompt cache, where `protocol_default` goes by \
     which model it is as well as by its provider's `protocol`; `reads_images`, whether it \
     reads images; and `supports_tools`, whether it takes tools. `output_limit` alone \
     has a fourth source, `provider`: the model's endpoint has itself stated the limit, in \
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
     `update` changes one model's default effort, changes how far its earlier reasoning is sent \
     back, sets any of the five answers or clears the model's own, makes the model the \
     installation's default model, makes it the Light work model or leaves the installation \
     with none, or does any of these in one call. It returns the values the model is then \
     served with, each with its source as `list` gives them, and the installation's \
     `default_model` and `light_model` as they then stand. \
     An `update` is refused whole, changing \
     nothing it named, in four cases, and in each a call that leaves the refused argument out \
     still changes the model's other settings. One that carries `reasoning_replay` for a model \
     on a provider of one of those four protocols is refused whatever value it gives, null included. One \
     that sets `reads_images` to true for a model on such a provider is refused. One that \
     carries `make_default`, or sets `make_light_work` to true, for a switched-off model is \
     refused, since only the person switches a model back on, in Settings; an `update` changes \
     a switched-off model's other settings as it does any model's. \
     One that sets `default_effort` to a level, or changes the level a \
     model has, is refused where the model is served no effort control as things then stand, so \
     that no request to it would carry an effort setting; the error names the model and says to \
     remove the setting. Whether a model is served an effort control is settled by its own \
     effort setting, or, where it has none, by its provider's listing, or, where the listing \
     says nothing of effort, by what its provider's `protocol` gives the model. `list` gives \
     `default_effort` as a turn that starts on the model is served it, not as it was saved. A \
     saved level the model lacks is given as the level it is clamped to. A default effort \
     already saved is kept when the model's listing later stops serving it an effort control, \
     and no request to the model then carries it: `list` gives `default_effort` as null beside \
     the source that still holds it, `model` or `listing`, where a model with no default at all \
     has a null source too. A model that takes no level, because its reasoning is only on or \
     off, carries `effort_switches_reasoning: true`, which every other model leaves out: its \
     `default_effort` is `off` where its sessions start with reasoning off, and any other level \
     means they start with it on, at a depth the model chooses.\n\n\
     It applies when the person asks which providers or models are configured, or asks for one \
     of these settings to be changed. A request to make a provider the default is a request for \
     one of its models to become the installation's default model; where the provider serves \
     more than one and the person has not said which, ask them. A request for a second model \
     to take the simpler work, beside the one conversations run on, is a request for a Light \
     work model, which `make_light_work` sets. Whether a model reasons, and \
     how hard, is `default_effort`. `reasoning_replay` governs only what is done with reasoning \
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
     offered. For the model ids an agent definition or a workflow call may name, and the effort \
     levels each model is served at, use `model_list`; to give one agent its own model, or to \
     mark the work delegated to it as light, use `agent_definition`; to read or change the \
     effort of this session alone, use \
     `session_effort`.\n\n\
     An `update` changes Settings for the whole installation, not only this session. It is in \
     force for turns that start after it: a session keeps a model or an effort chosen for it, \
     so that a new default model reaches only conversations opened after the change and a \
     new Light work model only light work started after it, \
     while a change to `reasoning_replay`, `accepts_supplied_reasoning`, \
     `drops_earlier_reasoning`, `reads_images` or `supports_tools` reaches every session on the \
     model from its next turn, and a change to `effort_change_costs_cache` governs every change \
     of effort made after it. It is written to \
     the audit trail against the calling session and the provider, naming each setting it \
     changed with the value before and after. The person sees the new value in Settings. Adding \
     or removing a provider or a model, switching a model on or off, changing an endpoint and \
     storing a credential are done by the person in Settings: this tool neither returns nor \
     accepts a credential.";

pub(super) const IGNORED: &[IgnoredArguments] = &[IgnoredArguments {
    action: "list",
    arguments: &[
        "provider",
        "model",
        "default_effort",
        "reasoning_replay",
        "accepts_supplied_reasoning",
        "drops_earlier_reasoning",
        "effort_change_costs_cache",
        "reads_images",
        "supports_tools",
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
                "description": "Use list alone to read every provider with its models, switched-off ones included, and the installation's default model and Light work model. Use update to change one model's settings; it needs `provider`, `model` and at least one of `default_effort`, `reasoning_replay`, `accepts_supplied_reasoning`, `drops_earlier_reasoning`, `effort_change_costs_cache`, `reads_images`, `supports_tools`, `make_default` and `make_light_work`. It is refused whole where it carries `reasoning_replay` for a model on a provider whose `protocol` is `codex`, `antigravity`, `claude-subscription` or `plugin`, sets `reads_images` to true for such a model, carries `make_default` or sets `make_light_work` to true for a switched-off model, or sets or changes a `default_effort` level on a model that is served no effort control."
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
                "description": "For update: the reasoning effort a session on that model runs at while no effort is chosen for the session itself, as the person can when starting it or at any point after. The levels run from off, lowest, to max, highest. `model_list` shows the levels each model is served at as asked. A level outside a model's list is still accepted here, and is served at the nearest level the model has. On a model that list gives with `effort_switches_reasoning: true`, which takes no level, `off` starts sessions with reasoning off and every other level starts them with it on, at a depth the model chooses. A model whose list is empty is served no effort control: going by its own effort setting, or, where it has none, by its provider's listing, or, where the listing says nothing of effort, by what its provider's `protocol` gives the model, no request to it would carry an effort setting. An update that sets a level on such a model, `off` included, or changes the level it has, is refused with nothing else in the call applied, and the error names the model and says to remove the setting. Call again without this argument to change that model's other settings; this tool cannot give a model an effort control. A level already saved is kept when the model's listing later stops serving it an effort control, and its requests then carry none. Null clears the model's own default and is never refused. The default its provider's listing declares then applies, if it declares one, with one exception. A listing that gives a model only a reasoning switch declares its default as on or off and names no level, so that default applies only where the switch is the control the model is served, which list shows as `effort_switches_reasoning: true`. Where the model is served named levels instead, because its own effort setting or its provider's `protocol` gives them, the listing has named none of them and gives the model no default. With no default from the model or its listing, the result gives `default_effort` as null with a null source, and requests to the model carry no effort setting unless one is chosen for the session."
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
            "make_default": {
                "const": true,
                "description": "For update: makes the model the installation's default model, so that a new conversation opens on it unless the person or its agent's definition picks another, and work that belongs to no conversation runs on it, served by its provider, except in a topic whose own configuration names a model. A conversation already open keeps the model it is on, and so does the work it sets going. The model that was the default stops being it. To move the default, call update on the model that should become it. It is refused, with nothing else in the call applied, for a model whose `offered` is false in list: a switched-off model cannot be the default until the person switches it back on in Settings."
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
                    { "required": ["reasoning_replay"] },
                    { "required": ["accepts_supplied_reasoning"] },
                    { "required": ["drops_earlier_reasoning"] },
                    { "required": ["effort_change_costs_cache"] },
                    { "required": ["reads_images"] },
                    { "required": ["supports_tools"] },
                    { "required": ["make_default"] },
                    { "required": ["make_light_work"] }
                ]
            }
        ]
    })
}
