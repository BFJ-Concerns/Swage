---
description: Conversational and API agent-definition authoring, operator guidance (AGENTS.md), tool permissions, approval mechanics, dispatch-bound grant intersection, effort resolution, topic-targeted session creation, context configuration, voice configuration, experimentation controls, succession compaction, and carrying on after repeated failures
---

# Agents and permissions

## Agent definitions

An agent definition is a reusable configuration that gives a session its
character — its instructions, model preference, tool permissions, skills,
and optional output schema. Each definition carries a stable `id` that sessions reference.

| Field | Purpose |
|---|---|
| `id` | Stable agent id; sessions reference it |
| `topic_id` | Absent = global; a topic UUID = topic-scoped, shadows a global definition with the same id within that topic |
| `display_name` | Human-readable label |
| `description` | Required free-text description |
| `instructions` | Appended after operator instructions; replaces outright when operator instructions are empty |
| `model_id` | Optional model preference; saving requires an id in the configured model catalogue. Choose the model when starting a session. |
| `tool_permissions` | Optional JSON permission overlay; intersects with the resolved config's grants — narrows, never widens |
| `skills` | Skill ids this definition activates |
| `output_schema` | Optional JSON Schema enforced on every final response |
| `output_max_retries` | Override for schema-validation retry limit |
| `light_work` | Marks the agent's delegated work light (default `false`): with no `model_id`, a child turn on the agent, or a workflow worker on it that names no model, runs on the Light work model where one is chosen (`settle_child_model`, `turn/delegated_model.rs`; `choose_worker_model`, `workflow/agent_call.rs`). A session a person opens on the agent is unaffected. |

A conversation created without an `agent_id` starts on its topic's starting
agent, else the installation's, else `gateway` (shown as **Assistant**). Where
the choice that applies names an agent that is gone or not selectable, it
starts on `gateway`. Read the one in force from `is_default` in `GET
/api/agent-definitions` or a topic's list. To change it use
`agent_definition`'s `set_default` and `clear_default` (see [Creating and
editing definitions](#creating-and-editing-definitions)), or `PUT /api/agent-definitions/default`. `agent_id` on
`POST /api/conversations` names another agent for that conversation alone.

### How the overlay works

At each turn, the gateway overlays the session's topic and agent layers
(their `config.toml` files and `instructions/` directories, Global → Topic →
Agent) on the running configuration — the global layer as loaded at startup
and replaced by Settings saves — then overlays the agent definition on top.
The layers' directories, relative to the data root (`~/.swage`, or
`SWAGE_HOME`), are (`ScopeLocation` in `swage-core/src/scope.rs`):

| Layer | Directory |
|---|---|
| Global | the data root itself |
| General | `general/` |
| Other topics | `topics/<slug>/`; `slug` is the topic's field in `GET /api/topics`, which the `topic` tool's `list_topics` calls |
| Agent in a topic | `topics/<slug>/agents/<agent_id>/` |
| Agent in the general scope | `general/agents/<agent_id>/` |

`agent_id` is the session's `agent_id` (on every conversation read).

The definition is overlaid on the resolved configuration field by field:

1. Instructions are appended to the configuration's `instructions`
   (`apply_agent_definition` in `turn/configuration.rs`).
2. `allow` lists intersect after bundle expansion: each side is expanded
   with its own `bundles` (`expanded_allow`, `apply_tool_permission_bound`)
   and the concrete names are intersected, so `browsing` against
   `browser_navigate` keeps `browser_navigate`. A wildcard list defers to
   the other list. `deny` lists are unioned, a
   definition's bundle names standing for its own bundles, else the
   configuration's.
   A malformed overlay is logged and ignored (the config's own grants
   stand).
3. `declared_skills` is replaced by the definition's skills; `output.schema`
   and `output.max_retries` are replaced only when the definition sets them.

### Creating and editing definitions

Definitions can be created and edited through two surfaces:

**Conversation.** Ask an agent with the `agent_definition` tool granted to
create or edit an agent for future sessions. The shipped
`definition-authoring` bundle contains `agent_definition` and `task_definition`.
Under **Settings → Tools**, add `definition-authoring` to **Tool allow
rules** if the rules are restricted; the default `*` already allows it.
The bundle of that name under **Tool bundles** must hold `agent_definition`
and `task_definition` if the shipped mapping has been overridden. Denies and narrower agent or
delegation grants still apply; this tool cannot grant itself access.

| Operation or field | Behaviour |
|---|---|
| `action` | `create`, `update`, `delete`, `list`, `set_default` or `clear_default` |
| `create` | Requires `id`, `display_name`, `description`, and `instructions`; refuses an existing id at the chosen scope |
| `update` | Requires `id` at the chosen scope; changes only supplied fields and refuses a missing definition. Supplied text replaces the whole field. |
| `delete` | Requires `id` at the chosen scope; permanently removes the definition and refuses a missing one. Schedules that run as it stop until it is restored at that scope, and the answer lists them in `schedules_that_no_longer_run` (`id`, `message`) |
| `list` | Returns the effective definitions for the selected place, built-ins included, with `selectable` and `is_default`. The response includes `default_agent` only where that place has a choice of its own. The global list excludes definitions local to General |
| `set_default` | Requires `id`, as `list` shows it; makes that agent the one new conversations start with. `global` scope sets the installation's choice (a global definition or the built-in assistant), `topic` the calling session's topic's own (any selectable agent). Changes no definition |
| `clear_default` | Removes the choice at the selected place. A topic then follows the installation's, and the installation uses the built-in assistant |
| `scope` | `topic` by default for `list`, `global` otherwise. `topic` targets the calling session’s topic (General when no topic is selected). Topic definitions shadow global definitions with the same id. Update and delete address the specified scope. |
| `topic` | With the `topic` grant, a topic name or id for `list`, `set_default` and `clear_default` only. Incompatible with global scope. This grant alone offers those actions for any topic and the installation, with no editing rights. |
| `model_id`, `tool_permissions`, `skills`, `output_schema`, `output_max_retries` | Optional on create. On update, omission preserves the field; `null` clears it (`skills` becomes empty). |
| `light_work` | `true` or `false`; `false` when omitted on create. On update, omission keeps the mark, `false` removes it, and `null` is refused. |

`display_name`, `description`, and `instructions` cannot be cleared with
`null` on update. Agent ids use lowercase ASCII letters, digits and hyphens;
the display name must not be blank. Skill names must be non-empty and unique,
permission overlays must be valid, and output contracts must be valid JSON
Schemas. Saving an unknown model id is refused with the configured ids.
At run time, a definition model the catalogue no longer offers refuses the
turn (`ensure_model_offered`, through `conversation_model_config` in
`turn/configuration.rs`), naming the agent, the model and why
(`switched off in Settings` or `no longer offered`), where neither the
request nor the session selects a model and no task definition names one,
and where a delegation has no fixed selection and its task names no model;
it never falls back to the default model. A task definition's `model_id`
replaces the agent's (`apply_task_definition`) and is refused the same way,
naming the task, when the catalogue no longer offers it. A workflow call
that inherits the agent's model falls back to its declared `fallbackModel`
instead (see [Agent model fallback](workflow-engine.md#agent-model-fallback)). Tool grants can only narrow the configuration's
grants; `require_approval` is refused even
as an empty list. Set approval requirements in configuration files. The shipped
**Assistant** (`gateway`) and **Memory curator** (`memory-curator`) cannot
be changed or deleted through this tool.

**Settings → Agents** shows the definition's instructions, model preference,
tool permissions, skills and output contract; **Agent** in the new-session
picker offers selectable definitions visible in that scope. Creating a
definition does not switch the current session to it. In **Activity**, choose
**Record**, then **Setting changes**. Each create, update and delete records
the whole prior and new state; expand **Full state before and after** to read
them.

**API.** `POST /api/operator/agent-definitions` and `PUT
/api/operator/agent-definitions/{agent_id}` each save a whole definition; an
optional field left out is cleared. `POST` creates one, and answers 409 where
the scope already has a definition of that id, changing nothing. `PUT`
replaces the one with that id at that scope, or creates it. `DELETE
/api/operator/agent-definitions/{agent_id}` (`topic_id` in the query for a
topic's) deletes one and answers with `schedules_without_agent`. A complete
`POST` body:

```json
{
  "id": "researcher",
  "display_name": "Researcher",
  "description": "Finds information in files and on the web.",
  "instructions": "Cite the file path or web address for each finding.",
  "tool_permissions": {
    "allow": ["knowledge_search", "knowledge_orient", "docs_read", "file_read", "url_fetch", "web_search"],
    "deny": ["file_write", "file_edit", "shell", "python_execute", "configuration", "memory-authoring", "surfaces-write", "knowledge-write", "scheduling", "browser_actions"],
    "bundles": {}
  }
}
```

The `deny` list above is only a partial blocklist, not a complete read-only
boundary: other tools that write or act (`plugin_package`, `plugin_settings`,
`workflow_save`, `workflow_run`, `conversation`, `secret`, `task_definition`,
the `knowledge-curation` and `knowledge-citation` bundles, and any tools
installed by plugins later) remain available unless also denied.

Getting a tool by name is separate from permission to make the call. `allow`
narrows only the tools the agent starts with: under `workspace` with questions
enabled, Swage asks before the agent gets a non-denied tool outside `allow`;
under `takes_what_it_needs`, `unrestricted_but_asks`, `unrestricted` or
`dangerously_skip_permissions`, the agent gets any non-denied tool by name
without asking (unless it is listed in `waits_for_yes`, which still waits
under `takes_what_it_needs` and `unrestricted_but_asks`). Making the call then
still waits if the tool is in `waits_for_yes` or `require_approval` when the
session reviews calls, or — for any non-`Observe` call (not read-only tools
such as `file_read`) — whenever `ask_before_changes` is on. `unrestricted`
and `dangerously_skip_permissions` pass over `waits_for_yes` and
`require_approval`, while `deny` and `ask_before_changes` (for non-`Observe`
calls) still apply under every preset. To keep an agent read-only as tools are added, run it under
`workspace` with questions enabled and/or `ask_before_changes`, alongside any
specific `deny` entries.

`description` is required. `topic_id` scopes the definition to one topic;
omit it for a global definition. `tool_permissions` is a JSON object with
`allow`, `deny`, and `bundles`. `bundles` defines what a bundle name in either
`allow` or `deny` stands for. A `deny` name that `bundles` does not define
stands for the bundle of that name in the configuration the definition runs
under, and withholds its tools (`definition_permissions` in
`turn/configuration.rs`). `allow` never reads the configuration's bundles, so
with `"bundles": {}` name each tool there. The same holds of a task
definition's `tool_permissions`.

Fields not shown
above (`model_id`, `skills`, `output_schema`, `output_max_retries`,
`light_work`) are optional.

A definition request whose `tool_permissions` contains `require_approval`
is refused with HTTP 422, including when its value is an empty list.

## Configuration in conversation

Each configurable domain is one tool whose name is also its grant. It is the
`entity_kind` of most of its `configuration_change` records too
(`swage-tool/src/configuration.rs`). The others: a topic's folders are
`workspace_attachment`, `set_default_agent` is `agent_definition`,
`save_provider_wrappers` is `provider_call_placement`, a link code is
`channel_link_code`, reference material is `material`, and
`set_conversation_effort` is `session_effort`. The shipped `configuration`
bundle is `agent_definition`, `model_provider`, `topic`, `security_settings`,
`settings`, `skill`, `channel` and `turn_graph`.

`*` grants every tool except the parts requiring `workflow` or `workflow_question` by name. Whether an agent can change its limits without asking
depends on [how the calling turn runs](#what-waits-for-a-yes).

A tool marked route-made below is made from the routes its page calls
(`swage-gateway/src/tool/resource/`). A call names an `operation` with its
`path`, `query` and `body`, and the route's own handler serves it, with the
checks a person's request meets. `explain: true` returns an operation's
parameters and body schema and runs nothing.

| Tool | Actions | Changes |
|---|---|---|
| `agent_definition` | see [Creating and editing definitions](#creating-and-editing-definitions) | Authored definitions, global or the conversation's topic. `set_default` and `clear_default` choose the starting agent, as `topic`'s `set_default_agent` does, and are reviewed as it is (`CallEffect::Admit`). A session that reviews calls asks about each action separately |
| `model_provider` | `list`; `update`: see [Model settings](#model-settings) | The install's providers and models |
| `session_effort` (in `session-authoring`, not in the `configuration` bundle) | `read`; `set`: see [The session's effort](#the-sessions-effort) | The calling session's chosen effort only |
| `settings` | Route-made (`tool/resource/settings.rs`): `get_settings`, `change_settings`, `discover_provider_models`, `check_provider_model`, `describe_provider_capabilities`, `get_provider_wrappers`, `save_provider_wrappers`, `get_restart_status`, `restart_gateway` | The install's [Settings document](#settings-from-an-agent) and [provider call wrappers](#editing-provider-call-wrappers) |
| `skill` | Route-made (`tool/resource/skill.rs`): `list_skills`, with `topic_id` in `query` to include a topic's, `agent_id` one agent's own, and `every_agent` those only an agent's directory holds; `switch_skill` | Whether a skill is on for the install, at once, the calling turn's later calls included |
| `channel` | Route-made (`tool/resource/channel.rs`): `list_channel_statuses`, `list_channel_links`, `list_channel_link_codes`, `create_channel_link_code` | Link codes, for Telegram alone, each used once and lasting 24 hours. A chat that redeems a new code moves to that code's topic and agent, in a new session. `list_channel_link_codes` gives an agent each code as `[REDACTED]`. An agent's code with a `home_target` is refused, and `list_channel_links` gives an agent a link's `home_target` with its `url` cut to its origin |
| `topic` | Route-made (`tool/resource/topic.rs`): `list_topics`, `get_topic`, `create_topic`, `update_topic`, `delete_topic`, `list_topic_workspaces`, `list_directories`, `attach_topic_workspace`, `update_topic_workspace_trust`, `relink_topic_workspace`, `detach_topic_workspace`, `list_topic_default_surfaces`, `add_topic_default_surface`, `remove_topic_default_surface` | Topics as the sidebar and a topic's settings page change them. See [Topics from an agent](#topics-from-an-agent) |
| `conversation` (not in the bundle) | Route-made (`tool/resource/conversation.rs`): `list_recent_sessions`, `list_conversations`, `search_conversations`, `list_topic_sessions`, `get_conversation`, `create_conversation`, `create_topic_session`, `list_conversation_branches`, `get_thread`, `create_conversation_branch`, `abandon_thread`, `cancel_conversation_turn`, `delete_conversation`, `list_session_materials`, `create_material`, `archive_material`, `set_conversation_model`, `get_conversation_effort`, `set_conversation_effort`, `get_permission_preset`, `switch_permission_preset` | Conversations as the sidebar and the conversation view change them. `search_conversations` (`service/conversation/search.rs`) looks in the text recorded for every thread, and builds and masks the view of only those that can match, so a search shows no more than `get_thread` does; An agent's `get_thread` and `get_conversation` take a `view` in place of the route's query (`tool/resource/reading/transcript.rs`): the first read is the whole thread where it fits in one answer, and otherwise the last account or summaries and an outline, with a `note` on what is left out and how to search or open it. An agent reading its own thread is spared the texts it still has in view (`history_in_view`), never those a summary replaced or its turn's assembly left out. The browser's reads are unchanged. `PUT /api/conversations/{id}/model` makes a model the conversation's from its next turn through `conversation_model::select`, by its catalogue key or an alias. Stopping and deleting the calling session are refused with 409 (`RouteCaller::is_session`). `PUT /api/conversations/{id}/effort` sets any conversation's effort through `conversation_effort::set`, recorded as `session_effort` against the calling session; `session_effort` stays the calling session's own. Sending and reply controls are `conversation_turn`'s. See [Permission presets](#permission-presets) for switching an open session. |
| `secret` (not in the bundle) | Route-made (`tool/resource/secret.rs`): `list_secrets`, `get_secret`, `create_secret`, `generate_secret`, `rotate_secret`, `revoke_secret`, `restore_secret`, `validate_secret`, `change_secret`, `remove_secret` | The secrets API. No answer to an agent carries a value. See [Secrets from an agent](#secrets-from-an-agent) |
| `remembered_answer` (not in the bundle) | Route-made (`tool/resource/remembered_answer.rs`): `list_remembered_answers`, `list_topic_remembered_answers`, `forget_remembered_answer` | Settings → Security's remembered answers. `forget_answer` records `answer_forgotten` with `source` and the forgetting agent, its session and turn (`agent_id`, `agent_session_id`, `agent_turn_id`), beside the answer's own `session_id`. |
| `recovery_export` (not in the bundle) | Route-made (`tool/resource/recovery_export.rs`): `list_recovery_exports`, `create_recovery_export` | `POST /api/recovery/exports` captures an export and answers `RecoveryExportSummary` alone (`onboarding::capture_gateway_recovery_export`); Settings → Recovery's **Export now** calls it too. The export carries the value of every `managed` secret, and an `env`, `file` or `command` secret, a login in the person's own password store included, by its reference alone, so `GET /api/recovery/exports/{id}` and `POST /api/recovery/import` are in no manifest and no agent's reach. |
| `conversation_turn` (stand-in; not in the bundle) | Route-made (`tool/resource/conversation_turn.rs`): `submit_turn`, `get_turn`, `list_reply_controls`, `invoke_offered_reply_control`, `invoke_reply_control`: see [Acting in another conversation](#acting-in-another-conversation) | `POST /api/turns` and the reply-control routes, in a conversation outside the calling agent's own work, or one the agent opened |
| `pending_question` (not in the bundle) | Route-made (`tool/resource/pending_question.rs`): `list_pending_questions`, `answer_pending_question` | The questions in Activity's *Waiting on you*. See [Answering another conversation's question](#answering-another-conversations-question) |
| `surface` (not in the bundle) | Extends `surface_read`, `surface_write` and `surface_library` to every session and to saved content. Calls using this grant keep their route's approval action, including calls saved under `surface` with `operation`, `path`, `query` and `body`. | `operation/surfaces.rs` selects the grant. A call within the tool's own grant uses it where held. Otherwise the dispatcher makes the calling session explicit for an agent holding only `surface`. The handler checks the target and passes the calling agent to the surface service. |
| `workflow` (not in the bundle) | Route-made (`tool/resource/workflow.rs`): `list_workflow_scripts`, `get_workflow_script`, `list_workflow_runs`, `get_workflow_run`, `cancel_workflow_run`, `resume_workflow_run` | A topic's saved workflows, read only: `GET /api/workflow-scripts/{id}` returns `WorkflowScriptDetail`, the script with its `source`, so a change through `workflow_save` can start from what is saved. Runs as Activity shows them; a Stop through the tool records `WorkflowRunCancellation` with `source` `agent request`, the calling agent's id as `actor` and the calling session. Answering a run is `workflow_hold`'s and `run_event_post`'s in the agent's own topic, and `workflow_question`'s in any. |
| `workflow_question` (stand-in; not in the bundle) | Route-made (`tool/resource/workflow_question.rs`): `answer_workflow_run_hold`, `post_workflow_run_event` | What a workflow run in any topic waits for. See [Answering a workflow run](#answering-a-workflow-run) |
| `turn_graph` | Route-made (`tool/resource/turn_graph.rs`): `get_turn_graph`, `get_turn_graph_revision`, `diff_turn_graph`, `propose_turn_graph`, `activate_turn_graph_revision` | The install's turn graph as **Settings → Turn graph** changes it. A proposal carries the whole graph. It is recorded as the next revision whether or not it validates; a valid one serves at once, an invalid one leaves the earlier revision serving. Either change names the revision it `replaces`, and is refused unrecorded where another serves. Both changes are in `admits`, so a session that reviews calls asks about each. A change is recorded as `turn_graph_revision_activated` or `turn_graph_revision_failed` against the calling session. See [Turn graph](interfaces-and-tooling.md#turn-graph) |
| `security_settings` | `read` with `scope` (`install`, `topic` or `session`), `save` with `scope` (`install` or `topic`); `topic_id` for topic scope only | Session scope reads the running session's `permission_preset` and `ask_before_changes`; a `save` there is refused, `conversation`'s `switch_permission_preset` being what changes them. Every `save` is a change to the limits (`Tool::changes_limits`). Installation and topic scope support `sandbox_enabled`, `sandbox_network`, `local_sockets`, `egress_hosts`, `browser_hosts`, `require_approval`, `access_gate` (install only), `permission_preset`, `ask_before_changes` and `waits_for_yes`; `null` clears a scope's setting. `read` returns `effective`, `overrides`, `relaxed` and `available_tools` for the scope. `effective` is the scope's cascade result and no one session's state: its `permission_preset` and `ask_before_changes` are how a new session starts, and a session whose preset was switched follows its own. A topic's reading is asked for here, one scope at a time. See [Editing security lists](#editing-security-lists) for the required `list_baseline` |
| `plugin_settings` (not in the bundle) | `list`, `read` with `plugin`, `section` and optional `key`, or `save` with those arguments plus `revision`, `values` and optional `baseline` | A plugin section's defaults or one catalogue key's values. See [Editing plugin settings](#editing-plugin-settings) |
| `plugin_package` (not in the bundle) | `list`; `install` with `source_path`; `enable`, `disable`, `remove` with `plugin`; `grant_secret` with `plugin`, `revision`, `secret_name` and `secret_id`, `revoke_secret` without `secret_id`; enablement changes with `scope` (`topic`, `install`, `none` for install only) and `topic_id` (`topic_id` alone means `scope` `topic`), defaulting with neither to the session's topic or, in the general scope, the install | Installed plugins, their enablement and secret grants, through `plugin::installation` and `PluginService::{remove, set_secret_binding}`; recorded as `plugin_installed`, `plugin_enabled`, `plugin_disabled`, `plugin_removed`, `secret_granted` and `secret_revoked` audit events against the session, not as `configuration_change`. `list` gives each plugin's declared `secrets` with `granted_secret_id`. An agent's grant is refused unless the secret is managed and owned by `agent`, checked in the transaction that writes it (`PluginStore::set_plugin_secret_grant`): a plugin's isolate reads what it is granted, and the agent may have installed it. `remove` and `revoke_secret` are `Act`; `install`, `enable` and `grant_secret` are `Admit`. See [Plugin packages](interfaces-and-tooling.md#plugin-packages) |

`list` and `read`, and a route-made tool's `explain` and the operations that
only read, are observations (`Tool::effect` returns `Observe`): with the tool
granted they run unasked in a session that asks before changes, where every
other action waits for a yes. An operation only reads where its route is a `GET`, but for `topic`'s
`list_directories`; `settings`' `describe_provider_capabilities`, a `POST`,
only reads too. `settings`' `discover_provider_models` is a `POST`, since it
saves the listing it reads.

After the call hook and before validation, `Tool::normalise_call` drops
the declared arguments other than `action`, `scope` and `topic` for `agent_definition`'s `list`.
For `model_provider`, `session_effort`, `security_settings`, `plugin_settings`
and `plugin_package`, it drops the arguments in the tool's `IGNORED` table
for that action (`swage-tool/src/normalisation.rs`). Unknown arguments remain
and fail schema validation (`additionalProperties: false`). The call record
keeps the arguments as raised. A call that discarded arguments and was not refused also records the
arguments it ran with under `admitted_as` (`Admission::admitted_as` is absent
when they equal the raised ones).

The fields that name the caller differ by record. The call itself is in the
tool-call record either way. A record of something done to a conversation but
filed under none, or under another, names that conversation in its metadata as
`acted_on_session_id` (`swage_storage::name_acted_on`): deleting it, stopping
the run it dispatched, answering that run, changing its material, attaching
its folder, changing or firing a schedule that continues it.
`set_conversation_model` and `set_conversation_effort` have no such key: the
changed conversation is the record's `entity_id`. The audit list's session
filter (`involving_session`) finds a record by that key, by the session it is
filed under, by the session acted from, and by an `entity_id` that names the
session.

| Change | Record | Names the caller in |
|---|---|---|
| By `agent_definition`, `model_provider`, `session_effort`, `security_settings`, `plugin_settings` or `settings`; `update_topic`; `set_default_agent`; a topic's folders; `switch_skill`; `set_conversation_model`; `set_conversation_effort` | `configuration_change` | `source` (the tool), `session_id` |
| `check_provider_model` | `configuration_change`, `entity_kind` `model_provider`, action `keep_model_check` | Nothing: `source` is `model_check`, with no session |
| `create_channel_link_code` | `configuration_change`, `entity_kind` `channel_link_code`, with the code left out | `source`, `session_id` |
| By `turn_graph` | `turn_graph_revision_activated` or `turn_graph_revision_failed` | `session_id` |
| By `plugin_package` | `plugin_installed`, `plugin_enabled`, `plugin_disabled`, `plugin_removed`, `secret_granted` or `secret_revoked` | `session_id`; `source` too on the last three |
| By `secret` | `created`, `generated`, `changed`, `rotated`, `revoked`, `restored` or `removed` | `source`, `session_id` |
| `forget_remembered_answer` | `answer_forgotten` | `source`, `agent_id`, `agent_session_id`, `agent_turn_id`; `session_id` is the session the answer was remembered for, if any |
| By a stand-in | `agent_stood_in` | `source`, `agent_id`, `agent_session_id`, `agent_turn_id`; `acted_on_session_id` is the conversation acted in, where there is one, and `session_id` too unless the record has to outlast it |
| By `surface_write`, `surface_library` or a saved `surface` call | The surface's own events | `author` (the agent's id), `agent_id`, `agent_session_id`, `agent_turn_id`; `session_id` is the surface's session, where there is one |
| `add_topic_default_surface`, `remove_topic_default_surface` | `default_surface_designated`, `default_surface_withdrawn`, filed under no session | `author` (the agent's id), `agent_id`, `agent_session_id`, `agent_turn_id` |
| `cancel_workflow_run` | `cancellation_requested` on the run, or `drain_stop_requested` where its script had already returned or thrown | `actor` (the agent's id), `agent_id`, `agent_session_id` and `session_id` in the event's metadata; `source` is `agent request` |
| `create_conversation_branch`, `abandon_thread` | `thread_branched`, `thread_abandoned` | `agent_id`, `agent_session_id`, `agent_turn_id` |
| `cancel_conversation_turn` | `agent_stood_in`, and the turn's `state_transition` | As a stand-in's; the transition names nobody |
| `resume_workflow_run` | `started` on the run | Nothing |
| Creating or deleting a topic; deleting a conversation; creating, archiving, restoring or promoting material; `create_recovery_export` | `configuration_change`, filed under no session, so deleting one keeps it. Deleting a topic also records `plugin_enablement_cleared` for each plugin the topic had an enablement answer for | `source`, `agent_id`, `agent_session_id`, `agent_turn_id` |
| `validate_secret` | `accessed`; `access_failed` where the secret is not active; none where an active secret's value cannot be read or does not suit its kind | `session_id`; on `accessed`, also `agent_id`, `agent_session_id` and `agent_turn_id` in `detail` |
| Creating a conversation; `restart_gateway` | None of its own beyond the tool call | Nothing |

Changes apply to turns that start after them; a session keeps a model or
effort chosen for it. `switch_skill` and `settings`' `display` apply at once,
and `save_provider_wrappers` waits for a gateway restart, as
`restart_required` says.

### Editing security lists

Before a `security_settings` save, `read` the same installation or topic.
For each list you edit or reset (`local_sockets`, `egress_hosts`,
`browser_hosts`, `require_approval`, `waits_for_yes`), send two values under
the same field name.

- In `list_baseline`, copy the original array exactly from `overrides`,
  including `[]`. Use `effective` only where that field is absent from
  `overrides`. The installation's file may hold changes waiting for a restart.
- At the top level, send that array with just the requested edits. Keep
  approval objects intact, including `timeout` and `timeout_policy` unless
  the person asked to change them. Use `[]` to remove the entries you read
  or `null` to clear the override and inherit again.

Swage applies the differences to the saved and running lists separately.
With the original strings in `list_baseline.waits_for_yes`, sending
`waits_for_yes: []` keeps entries another editor added since the read.
If a conflict stops the save, nothing in that call was saved. Read the scope
again. If the edit or reset would undo another editor's change, ask the
person which to keep. Otherwise, rebuild the edit from the fresh reading,
using its original arrays as the new baseline.

### Settings from an agent

`change_settings` takes `{"change": {…}}`, a JSON merge patch over the
document `get_settings` returns: a named setting takes its value, an object
merges, a list replaces the list, and `null` removes an entry or clears a
setting. A setting that is one of several choices takes the choice the patch
names and keeps nothing of the other (`settings_change::lay_over`), so
`compaction_threshold` moves between `tokens` and `messages`. What the patch
leaves out keeps its value. A `default_model` moves `default_provider` to the
provider that serves it. A change is refused whole where it names something
the document has no place for, a value the reading only reports, or `null` for
an entry that is not there (`settings_change::name_without_a_setting`,
`refuse_what_a_change_cannot_carry`). Send `expecting` beside `change`, with
the settings you read and their values (`null` for one that was not there),
and the change is refused with 409, nothing saved, where any has changed
since. `restart_required` in the answer says that the change waits for a
restart. `check_provider_model` with `{model_id}` sends a configured provider
a few small requests to learn what one of its models does, and keeps the
answers. `restart_gateway` ends every running turn, and is refused, leaving
the gateway running, where a fresh start would fail on its program, store,
configuration or provider call wrappers (see [Data root
anchoring](interfaces-and-tooling.md#data-root-anchoring)).

What an agent reads: each address (a provider's `base_url`, the search
backend's `base_url`) as its origin, a provider's key as `has_credential`
alone, `api_key_env`, `api_key_secret_ref` and `state_dir` left out.

Refused from an agent:

| Change | Refused |
|---|---|
| Python `runtime_path`, browser `binary_path` | Setting or clearing |
| Browser `allow_hosts` | Setting or clearing here. `security_settings` saves it, as `browser_hosts` |
| A provider's `api_key_env` or `api_key_secret_ref` | Unless `null`. Give a key the agent has as `api_key` |
| A provider's `command` or `state_dir` | Setting, or clearing one the person set: it decides which program the turns run in and whose sign-in they use |
| A provider's `base_url`, `protocol`, `adapter` or `plaintext_credentials`, to a new value | Where the provider holds a key or an `api_key_env`, `api_key_secret_ref`, `command` or `state_dir`. Removing the provider is allowed |
| A provider's `base_url`, the search backend's `base_url` | Where the address resolves to a private, loopback, link-local or metadata address or one this machine holds, unless its scheme, host and port are already a provider's or the search backend's in the person's settings |

Later calls to an address an agent set are held to the same rule by the peer
each connection reaches, redirects included, and stop where it is refused. A
plugin wrapped around calls to such an address, or building them, is refused
every granted secret for them, and a call a wrapper reports a secret on is
stopped. `agent_set_addresses` in the settings answer names the settings that
hold such an address, by dotted path (`providers.<id>.base_url`). The person's
**Trust this address** in Settings makes one theirs and lifts both. Where an
agent moves the person's own service to another path on the same origin, the
record keeps that origin (`AgentSetEndpoints::owners_origins`) for as long as
an agent's address is at it, so the service stays reachable.

No tool lists the models of a provider not yet saved, reads a provider's
sign-in, or signs a provider in or out.

### Installing a plugin

Use [`plugin_package`](interfaces-and-tooling.md#plugins) with
`action: install` and `source_path`. Check `changed` and the returned `plugin`.
See [package approval](interfaces-and-tooling.md#plugin-packages) before
retrying a refused install.

### Editing plugin settings

Use `plugin_settings` to `list` sections and catalogue keys. Read the
section with a model's `key` for its effective values or omit the key for
the defaults. To save, keep the same plugin, section and optional key.
Copy the entire `read` result into `baseline`, including `overridden` for a
model, and send its `revision` alongside it.

Send only edited fields in `values`. Omitted fields and those unchanged
from the reading keep their latest values. Without `baseline`, a values
object replaces the whole section and requires every field. To clear a
model override, send `values: null` with the original baseline.

Swage refuses the save if the plugin revision changed, the override was
removed or the settings being reset changed. Read again and apply only
the requested change to the fresh reading. If edits conflict, ask the
person which to keep.

Saving a values object pins the complete resulting section. Stored changes
leave a `configuration_change` against the calling session, even when
pinning newly inherited fields leaves the effective values unchanged.
Repeating the same save or reset leaves no such entry. See [Reply controls
and plugin settings](interfaces-and-tooling.md#reply-controls-and-plugin-settings).

### Editing provider call wrappers

Follow [Saving wrappers with the settings tool](interfaces-and-tooling.md#saving-wrappers-with-the-settings-tool)
for `get_provider_wrappers`, `save_provider_wrappers` and recovery from
`save_unconfirmed`. Keep a wrapper with its own `problem` unless the person
chooses to update or remove it. It blocks provider calls while in force.

A save is `Admit`. Changing the list or replacing an unreadable file leaves
a `configuration_change` against the calling session. An identical list
leaves no such entry.

### Model settings

`model_provider`'s `update` takes `provider`, `model` and at least one of:

| Field | Values | `null` clears it, so that what applies is | Refused |
|---|---|---|---|
| `default_effort` | an effort level | the listing's default, where it declares one the model's effort control does not exclude | A new or changed level no request to the model would carry, naming the model; a level it already had is kept |
| `reasoning_replay` | `off`, `tool_rounds`, `every_request` | the listing's value, else the provider's default | For a `codex`, `antigravity`, `claude-subscription` or `plugin` provider, `null` included |
| `accepts_supplied_reasoning` | `true`, `false` | false where the listing says the model does not reason, else what a check of the model found, else the protocol's default | Never |
| `drops_earlier_reasoning` | `true`, `false` | what a check found, else the protocol's default | Never |
| `effort_change_costs_cache` | `true`, `false` | the listing's answer, else the protocol's for that model | Never |
| `reads_images` | `true`, `false` | the listing's value, else what a check found, else the protocol's default; always false where the provider's protocol carries no images | `true` for a provider whose protocol carries no images |
| `supports_tools` | `true`, `false` | the listing's value, else what a check found, else the protocol's default | Never |
| `several_tool_calls` | `true`, `false` | the listing's value, else what a check found, else null | Never |
| `effort` | `{control}` with `none`, `switch` or `off_only`; `{control: "levels", levels, can_disable}`; `{control: "budget", min_tokens, max_tokens, can_disable}` | the listing's control, else the one documented for the model ([Resolution](#resolution)) | A control the provider's requests cannot carry |
| `make_default` | `true` | — | For a switched-off model |
| `make_light_work` | `true` makes the model the Light work model; `false` leaves the install with none where this model is it, and otherwise changes nothing | — | `true`, for a switched-off model |

- A refused `update` applies none of its settings and records no change.
- `list` and `update` answer with `default_model` and `light_model` (null
  where no Light work model is chosen), and each model's `context_window`,
  `output_limit`, `default_effort`, `reasoning_replay`,
  `accepts_supplied_reasoning`, `drops_earlier_reasoning`,
  `effort_change_costs_cache`, `reads_images`, `supports_tools` and
  `several_tool_calls` in force, each beside a `<name>_source`: `model`,
  `provider`, `listing`, `check`, `protocol_default`, `not_known` where a
  check could not tell and the value is the protocol's, or null where no
  source gives a value. A model on a `codex`, `antigravity`,
  `claude-subscription` or `plugin` provider has `reasoning_replay` `off` from
  `protocol_default`.
- Both also give the control in force as `effort` with `effort_levels` (and
  `effort_switches_reasoning: true` for a switch), and the model's own
  `capabilities`. Only `list` gives `missing_from_listing`, when the
  provider's listing no longer names the model.
- An `update` of one setting is recorded under that setting's action
  (`set_model_default_effort`, `set_model_reasoning_replay`,
  `set_model_accepts_supplied_reasoning`, `set_model_drops_earlier_reasoning`,
  `set_model_effort_change_costs_cache`, `set_model_reads_images`,
  `set_model_supports_tools`, `set_model_several_tool_calls`,
  `set_model_effort`, `set_default_model`, `set_light_work_model`,
  `clear_light_work_model`), one of several as `update_model_settings`.
- Adding providers or models, endpoints and credentials are `settings`'
  ([Settings from an agent](#settings-from-an-agent)). No credential is
  returned or accepted here.

### The session's effort

`session_effort`'s `set` takes `effort`, a level or `null` for the model's
default; leaving `effort` out is refused. A level the model does not list is
kept, and resolved when a turn runs ([Resolution](#resolution)). The change is
recorded as `set_session_effort` with source `session_effort`; one from the
Effort menu has the same action with source `operator_http`.

| Field in the answer | Value |
|---|---|
| `effort` | The session's chosen level |
| `model` | The catalogue key the next turn runs on: the session's `selected_model_id`, else its agent's model, else the scope's default |
| `model_default_effort` | The model's default as it is served; null where a turn would send no effort by default, or nothing describes the model |
| `effort_levels` | The levels it takes, with `effort_switches_reasoning: true` for a switch; null where nothing describes the model |
| `change_costs_cache` | Whether a change loses the provider's prompt cache; `true` where nothing describes the model |
| `previous_effort`, `status` | On `set` only; `status` is `changed` or `unchanged` |

### Acting in another conversation

`conversation_turn` changes nothing in the calling agent's own work: any
session that shares a lineage with it answers 409, except a conversation the
agent only opened with `conversation`, which it may send to
(`stand_in::refuse_sending_to_own_work`). It is refused before the person is
asked about it, as every stand-in's call on the agent's own work is
(`tool/resource/own_work.rs`). A session that reviews
actions reviews every change it makes, sandboxed or not. Each is recorded in
the conversation acted in as `agent_stood_in`: a message once it is accepted,
naming the `turn`; a control before its script runs, naming the reply's
`message` and the `invocation_id`, since what a control starts begins while
it runs. The message itself is stored with origin `user`.

- **Send.** `submit_turn`. Pass `thread_id` when the conversation has more
  than one branch: without it the message goes to the root thread. Skills the
  message names are activated, as from the composer; a person's own `POST
  /api/turns` activates none. The turn is unattended. Calls needing approval
  leave their question with the person and do not run without it.
  It runs under the
  narrower of the conversation's preset and the caller's.
- **A turn's request**, for the three below, is every message in
  `conversation`'s `get_thread`, read with `view.detail` `speech`, with
  `origin` `user` and that `turn_id`, in order. Its text is each one's `submitted_content`, or its `content` where
  it has none, joined with a blank line (`\n\n`); its attachments are all
  of theirs, in order. Send the attachments each time: a submission without
  them carries none.
- **Edit and resend.** Call `conversation`'s `create_conversation_branch` at
  that message with `before: true`, then `submit_turn` with the edited text
  and the new branch's `thread_id`.
- **Ask again.** Branch the same way before the first message of the turn's
  request, then send the whole request on the new branch.
- **Retry**, for a `failed` turn. Send the whole request on the thread it
  failed on, with `retry_of` the turn's id. With any other text or
  attachments it is sent as a new request, and nothing says so.

### Answering another conversation's question

`list_pending_questions` (`GET /api/approvals`) lists every open question, the
caller's own work included, each with the scopes it takes in `offered`,
narrowest first, and with `conversation_id`, the conversation whose work
asks, whether the question waits on that conversation or on one turn of it.
`answer_pending_question` (`POST /api/approvals/{id}`) refuses one, at the
person's word. Only the person allows: an agent's allowing answer to any
question is refused with 409 (`handlers/approvals.rs`,
`ONLY_THE_PERSON_ALLOWS`).

For a question that accepts an answer in words, the person can send “allow”
or “don't allow” by voice or as the whole message in a linked chat that
received it. The browser’s message box sends those words to the agent. “Allow” alone takes the first scope in
`offered`. Suggest a wider scope only if the question offers it. If several
questions are open in a linked chat, point them to the
[choice Swage offers there](#questions-that-wait-and-answers-in-words).

Each refusal is recorded as `agent_stood_in` with `approval` (the question's id)
in the asking session's trail.

### Answering a workflow run

`workflow_inspect` reads the questions with the `workflow` grant across
topics. With `workflow_question`, `workflow_control` accepts `for_person: true`
on `answer` and `post_event`. The question id selects the route for an
answer. Both routes require a fresh approval each time.

| Operation | Route | Body |
|---|---|---|
| `answer_workflow_run_hold` | `POST /api/workflow-runs/{id}/holds` | `{hold_id, verdict, note?}`: the script receives `note` beside the verdict |
| `post_workflow_run_event` | `POST /api/workflow-runs/{id}/events` | `{kind, payload}` |

409 where the run comes from the caller's own work:

- a run dispatched by the caller, by a session that started it, by one it
  started or opened, or by one the same work started;
- a run dispatched elsewhere by a reply control the caller ran, or in a turn
  started by the caller's message, reply control or schedule (one it made,
  changed, resumed or fired);
- a run the caller works in;
- a run started by another run, where a run between it and the first is no
  longer stored;
- a run dispatched without a complete record of the work behind it.

Deleting a conversation or schedule on the way changes none of this. The hold or
event names the agent as its source (`surface` `agent`), and `agent_stood_in` is
recorded with `workflow_run` (the run's id) under no session, naming the
dispatching one as `acted_on_session_id`.

### Topics from an agent

- **Reviewed even in a sandboxed turn** (`CallEffect::Admit`), in a session that
  reviews calls: `list_directories`, attaching, trusting and relinking a
  folder, and `set_default_agent`.
- `list_topics` gives an agent no `security` or `security_error`. Read a topic's
  checks with `security_settings`.
- Existing calls to the three starting-agent operations still work. Only `agent_definition` advertises the choice.
  `set_default_agent` (`PUT /api/agent-definitions/default`) sets the
  installation's starting agent with no `topic_id`, and a topic's with one.
  `list_general_agent_definitions` and `list_topic_agent_definitions` give the
  agents it can choose, by id and display name, with the current one marked
  `is_default`. In the general list this marks General's effective choice,
  including its own override. `default_agent` there is the installation's
  choice (`handlers/agent_definitions.rs`).
- `delete_topic` answers 409 to an agent whose own session is in the topic,
  and to anyone where the topic holds orientation cards, citations or curation
  assertions. Neither refusal stops anything in the topic. It also answers 409
  where a workflow run there has not ended 30 seconds after being told to
  stop: what was running has been stopped, and the call can be made again. The
  general scope cannot be deleted.
- `delete_topic` and `delete_conversation` answer with the body of their
  route, `TopicDeletionResponse` and `ConversationDeletionResponse`: the work
  stopped, the folders removed and kept, and the schedules deleted with it.

### Secrets from an agent

- `create_secret` takes only `backend_kind` `managed` with `owner_kind` `agent`.
  Anyone else naming the owner `agent` gets `validation_error`.
- `rotate_secret` takes only a managed secret, or a login kept in the person's
  own password store, and no `external_reference`.
- `change_secret` leaves `agents`, `waits_for_yes` and `kept_until` as they
  stand, and `remove_secret` takes only an agent-owned secret.
- `create_secret`, `generate_secret` and `rotate_secret` leave out
  `revealed_value`, so nobody is shown a generated value. Use it by `id` or
  `secret://` reference.
- When anyone but an agent writes the value of an agent-owned secret, the secret
  becomes `operator`-owned and every plugin grant an agent made of it is
  removed, each recorded as `secret_revoked`.

## Effort

Reasoning effort is a single provider-neutral vocabulary of seven levels,
ordered lowest to highest:

| Level | Wire spelling |
|---|---|
| Off | `off` |
| Minimal | `minimal` |
| Low | `low` |
| Medium | `medium` |
| High | `high` |
| Xhigh | `xhigh` |
| Max | `max` |

### Where effort is set

Effort resolves through a three-step fallback:

1. **Per-turn override** — an explicit `effort_override` passed by the
   caller (workflow dispatches, delegated turns).
2. **Session** — the effort chosen for the session. Set it with the `effort`
   field when creating the conversation, read it with
   `GET /api/conversations/{id}/effort`, and change it with `PUT` on the same
   path (`{"effort": <level>}`; `null` clears it). `session_effort` does the
   same for the calling session. A change reaches the next turn, never one
   already running, and is recorded as `set_session_effort` with the effort
   before and after. If the record cannot be written the call fails, though
   the change stands. `ConversationDetail.effort` and
   `ConversationResponse.effort` carry the chosen effort, and are absent
   without one. When the session is moved to another model that does not take
   the chosen effort, the effort is cleared: by a person's message, recorded
   with source `model_choice`, or by `set_conversation_model`, recorded with
   its caller. An effort the model does not list is otherwise kept, and clamped
   when a turn runs.
3. **Model default** — the row's own `default_effort`, else the listing's,
   unless the model's effort control excludes that level.

When none of these supplies a value, the turn sends no effort control.

Only an effort the person chose is stored: when conversation creation
omits `effort`, the session keeps none, and each turn takes the default of
whichever model serves it.

`EffortChoices` says what a model takes: `levels`, `switch_on` for a model
whose reasoning only switches, `served_default` (the level a turn is served
where neither its caller nor its session names one, unset where nothing says),
and `change_costs_cache`. Read it at
`ConversationModelCatalogue.effort_choices[<key>]` or
`SettingsResponse.model_effort_choices[<key>]`.

`change_costs_cache` says whether a request at another effort than the one
before loses the provider's prompt cache. It is the row's
`capabilities.effort_change_costs_cache`, else the listing's, else the
protocol's default: `true` for `anthropic` and for a Claude model id on any
other protocol (`claude-…` after the last `/`, with any prefix up to
`anthropic.` dropped, so OpenRouter's `anthropic/claude-…`, Vertex's
`publishers/anthropic/models/claude-…` and Bedrock's `us.anthropic.claude-…`
count), `false` otherwise. The routes apply a change at once and ask nothing;
the web composer asks the person first where the change costs the cache.

A listing's switch that names no field for it (one that says only that
the model reasons: `listed.effort` is `Switch`, the row has no
`capabilities.effort`, and neither the row's nor the listing's
`effort_parameters` names a `switch`) gives way to the control the
protocol documents for the model's id (`documented_effort_capability`,
named levels or a thinking budget) where there is one
(`declared_effort`), and is the model's control where there is none. A
switch field named by the row or the listing keeps the listing's switch.

A default effort is sent only where the model is served a control; over `None`
it is sent as none and the turn's record says so. Load validation refuses
`default_effort` only where `owner_effort` (the row's own
`capabilities.effort`, as its protocol carries it) is `Some` control that
serves no such level: `None`, or `OffOnly` with any level but `off`. A row
with no control of its own (`owner_effort` returns `Option::None`) is not
refused there. A Settings save or `model_provider` update that sets or changes
`default_effort` on a row whose `served_effort` serves no such level is
refused (`unserved_new_default_efforts`); an unchanged one is kept.

Config example:

```toml
[models.entries.sonnet]
provider_id = "anthropic"
model_id = "claude-sonnet-5"
default_effort = "high"
```

### Resolution

A model's `EffortCapability` is `ModelEndpointConfig::served_effort`:
`declared_effort` (the row's `capabilities.effort`, else the listing's
`listed.effort`) where the protocol carries it (`Protocol::carries_effort`),
`None` where a declaration exists that it cannot carry, and the adapter's
documented declaration (`documented_effort_capability`) where neither declares
one. The five shapes, by their value of `control` on the wire:

| Shape | Fields | Behaviour |
|---|---|---|
| `levels` | `levels: [Effort]`, `can_disable: bool` | The control takes named levels from a fixed set. `can_disable` governs whether `off` sends the model's own disable or clamps to the lowest supported level. |
| `budget` | `min_tokens: u32`, `max_tokens: u32`, `can_disable: bool` | The control takes a numeric thinking budget. The six non-off levels spread monotonically across the declared range. |
| `switch` | — | Reasoning only on or off: `off` resolves to `Disabled`, every other level to `Enabled` with a note that no level was sent. Carried by `openrouter` always (its own `reasoning.enabled` where no field is named), by `openai` only with `effort_parameters.switch` set (own, else listed), and by `plugin`, which carries every shape and hands the resolved control to the adapter; refused on the other protocols. |
| `off_only` | — | `off` resolves to `Disabled`; any other level is omitted with the note `model accepts only off; <level> omitted`. Its choices are `levels: ["off"]` with no `switch_on`. |
| `none` | — | No effort control; every intent is omitted from the request. |

`resolve_effort` (`swage-core/src/effort.rs`) is the single resolution
point. Rules:

- A level the model supports natively passes through.
- An unsupported level clamps to the nearest supported level below the
  request, or to the lowest supported level when nothing lower exists.
- `off` sends the model's disable when `can_disable` is true; otherwise
  clamps to the lowest level with a note.
- A budget model receives a monotone budget across its range (higher
  intent never resolves to a smaller budget).
- A model declaring `None` has the control omitted entirely.

A capability that cannot be honoured (empty levels, inverted budget
range) is refused at config validation (`EffortCapability::validate`),
not at resolution time.

### Adapter declarations

The built-in adapters declare:

| Adapter | Capability |
|---|---|
| Anthropic | Per model id, exact or with a `-YYYYMMDD` snapshot suffix (`anthropic_effort_capability`, `swage-config/src/effort_control.rs`); any other id returns `None`. `low`–`max` with `xhigh`: `claude-fable-5`, `-5-1`, `-5-2`, `claude-mythos-5`, `-5-1`, `-5-2`, `claude-opus-5-5`, `claude-sonnet-5-5` (`can_disable: false`); `claude-opus-5`, `claude-sonnet-5`, `claude-haiku-5-5`, `claude-opus-4-8`, `claude-opus-4-7` (`can_disable: true`). `low`, `medium`, `high`, `max`: `claude-mythos-preview` (`false`); `claude-opus-4-6`, `claude-sonnet-4-6` (`true`). `low`, `medium`, `high`: `claude-opus-4-5` and `claude-opus-4-5@20251101`, a separate id (`true`). |
| Chat Completions and Responses (OpenAI), OpenRouter | Per exact id, lower-cased, without a leading `openai/` or a `-YYYY-MM-DD` suffix (`openai_model_effort_capability`): see [OpenAI model ids](#openai-model-ids). Any other id returns `None` |
| Google | Budget (`google_effort_capability`, id trimmed and lower-cased): prefix `gemini-2.5-flash-lite` `512`–`24576` tokens, other prefix `gemini-2.5-flash` `1`–`24576` tokens; `can_disable: true`. Any other id returns `None`. |
| Codex | The same table less `minimal` and `max`, always `can_disable: false` (`codex_effort_capability`) |
| Antigravity, Claude subscription | `None` from the protocol; the program's listing declares levels, `can_disable: false` (`installed_program::account::models`) |
| Plugin | `None` from the adapter's own account; a plugin adapter's `models()` declares controls as a listing |

A catalogue entry's `capabilities.effort` overrides the listing's and the
adapter's declaration for that model.

#### OpenAI model ids

| Ids | `levels` | `can_disable` |
|---|---|---|
| `gpt-5`, `gpt-5-mini`, `gpt-5-nano` | `minimal`, `low`, `medium`, `high` | `false` |
| `gpt-5-pro` | `high` | `false` |
| `gpt-5.1` | `low`, `medium`, `high` | `true` |
| `gpt-5.2`, `gpt-5.4`, `gpt-5.4-mini`, `gpt-5.4-nano`, `gpt-5.5` | `low`, `medium`, `high`, `xhigh` | `true` |
| `gpt-5.2-pro`, `gpt-5.4-pro`, `gpt-5.5-pro` | `medium`, `high`, `xhigh` | `false` |
| `gpt-5-codex`, `gpt-5.1-codex`, `gpt-5.1-codex-mini`, `o1`, `o3`, `o3-mini`, `o4-mini` | `low`, `medium`, `high` | `false` |
| `gpt-5.1-codex-max`, `gpt-5.2-codex`, `gpt-5.3-codex` | `low`, `medium`, `high`, `xhigh` | `false` |
| `gpt-5.6`, `gpt-5.6-luna`, `gpt-5.6-terra`, `gpt-5.6-sol`, `gpt-6-luna`, `gpt-6-sol`, `gpt-6.1-terra` | `low`, `medium`, `high`, `xhigh`, `max` | `true` |
| `gpt-6.1-sol`, `gpt-6.2-sol`, `gpt-6.3-astra` | `low`, `medium`, `high`, `xhigh`, `max` | `false` |

#### What each protocol carries

`Protocol::carries_effort(effort, capabilities.effort_parameters)`
(`swage-config/src/model.rs`) accepts exactly these combinations of a row's
own declaration and its provider's protocol: `None` on every protocol; any
shape on `plugin`; `OffOnly` on `openai`, `openai-responses`, `anthropic`,
`openrouter` and `google`; `Levels` on `openai`, `openai-responses`,
`anthropic` and `openrouter`; `Budget` on `google`; `Switch` on `openrouter`,
and on `openai` when the row's own `effort_parameters.switch` is set; `Levels`
with `can_disable: false` on `codex`, `antigravity` and `claude-subscription`.
Config validation (`swage-config/src/validation.rs`) refuses every other
combination at `models.entries.<id>.capabilities.effort`.

One exception is not refused: a `Switch` row on `openai` with no own
`effort_parameters` (`leaves_switch_field_to_listing`) is accepted and
served no control until a listing names the field. A listing's
declaration is never refused; one the protocol cannot carry serves `None`.

### Audit trail

The turn's assembly report records the resolution under
`provider_visible.effort` as a `ResolvedEffort`:

```json
{
  "requested": "max",
  "control": { "kind": "level", "level": "xhigh" },
  "clamped_to": "xhigh",
  "note": "max unsupported; clamped to xhigh"
}
```

When the request was honoured as-is, `clamped_to` and `note` are `null`.
`GET /api/turns/{id}/context` returns it, and the inspector panel
(`TurnContextInspector.svelte`) renders it under Effective request.

## Effective agent registry

A fresh installation includes **Assistant** (`gateway`) and **Memory curator**
(`memory-curator`). The curator is visible in agent settings but is not
selectable for a new session. The new-session picker offers the starting agent
first, then every other selectable agent of the scope, `gateway` included.
Topic definitions shadow global definitions with the same id in that topic.
General-scope definitions shadow global definitions with the same id in
sessions without a topic.

`GET /api/agent-definitions` lists the general scope; `GET
/api/topics/{topicId}/agent-definitions` lists a topic's effective registry.
`POST /api/conversations` accepts `agent_id` for `gateway` or a selectable
authored definition visible to the target scope; other choices are refused.
Left out, it is the starting agent: the topic's, else the installation's, else
`gateway`. Wherever a caller names an agent, `default` means that starting
agent and `assistant` means `gateway`, unless a stored definition has that id.
`service::admit_named_agent` is that admission, and every entry point that
runs a caller-named agent applies it before reading the agent's files:
conversation creation, conversational delegation, delegate messages on `POST
/api/messages` (refused before the message is stored), and a workflow's named
`agent()` call or held worker. A workflow call with no agent runs the reserved
bare worker; the curator runs only through platform-origin memory curation.

A shipped workflow's roles (the research sweep's researcher, organiser,
and synthesist) are bare dispatches inside the workflow script, not
standalone agent definitions — they do not appear in the registry or the
picker.

## Operator guidance (`AGENTS.md`)

Operator-authored guidance is a second instruction source, parallel to the
`instructions/` directory. A file named `AGENTS.md` at the root of a
guidance directory is read, and its content enters every turn as an
instruction rule in the prompts element.

### Where it is read from

Two kinds of root are checked, in this order:

1. **Config root** (`~/.swage/` or `$SWAGE_HOME`) — always read. The
   resulting rule carries the `Global` provenance level.
2. **Trusted, readable workspace roots** — the active workspace and any
   workspace attachments that are both trusted and readable. Each produces
   a rule at the `Topic` provenance level.

A workspace root that is not trusted, or that is trusted but not readable
(e.g. a write-only attachment), contributes nothing: workspace content
enters the model's instructions only when both conditions are met. There is
no config knob to disable global guidance — an `AGENTS.md` at the config
root is always read.

### Ordering and layering

Global guidance appears before workspace guidance, so workspace rules
refine the operator's baseline rather than the reverse. Both layers append
after the resolved instruction baseline (the merged `instructions/`
content), extending it without replacing it. Agent-definition instructions
are appended to `config.instructions` before assembly, so they sit inside
that baseline (`PromptsElement::from_resolved_instructions`): configuration
instructions → agent-definition instructions → global `AGENTS.md` →
workspace `AGENTS.md`.

### Error handling

An absent `AGENTS.md` is silently skipped — a root without a guidance file
simply contributes nothing. A path that exists but is not a regular file
(e.g. a directory named `AGENTS.md`) is treated the same way. An
unreadable or non-UTF-8 file is logged as a warning and skipped — guidance
never fails a turn.

### Visibility in the context inspector

The turn context inspector's prompts element shows the provenance of each
rule by hierarchy level — e.g. `prompt rules (3 total: 1 Global, 2 Topic)`.
Operator guidance rules from the config root appear as `Global`; those from
workspace roots appear as `Topic`.

## Search configuration

`[tools.search]` configures `web_search`. SearxNG is the only supported backend.
The only fields are `provider_type` (must be `"searxng"`) and `base_url` (the
SearxNG instance URL). Unsupported provider types and unrecognised keys are
refused when configuration loads and when settings are saved. Without a
provider `web_search` is not registered for a turn (`Tool::cannot_work_here`),
nothing the model is sent names it, and a call of it, as from a Python program,
is refused with the reason.

The web search provider can be edited in the web UI under **Settings**; saved
changes apply to new turns.

## Tool permission model

### Permission presets

Use the following `permission_preset` values, ordered from least to most
freedom. The first three request the sandbox when enabled.

| Display name | Value | Access with ordinary questions enabled |
|---|---|---|
| Only what you gave it | `workspace` (default) | Asks for access beyond the run's grants. |
| Gets what it needs | `takes_what_it_needs` | Takes additional resources by name for the turn unless they require approval. |
| No limits, but asks about the short list | `unrestricted_but_asks` | Starts with broad access and asks for resources on the short list. |
| No limits | `unrestricted` | Runs without the sandbox and bypasses the short list and ordinary tool reviews. |

Explicit denials still apply. The separate `ask_before_changes` flag
(default `false`) applies to every preset. Together they form a
`PermissionChoice` (`swage-protocol/src/client/permission.rs`).

The scope default is `permission_preset` and `ask_before_changes` at the top level of
the configuration, a topic's over the install's; a scope that writes a preset
and no `ask_before_changes` has it off
(`swage_config::merge::ask_before_changes`). A session stores its own in
`sessions.permission_preset` and `sessions.ask_before_changes`, settled from
the scope default the first time the session is resolved
(`swage-gateway/src/permission_preset.rs`) and kept thereafter; the turn's
resolved config carries the session's choice. An effective agent definition
carries `session_start` (`permission_preset`, `ask_before_changes`,
`sandbox_enabled`): what a session opened with it starts with, which a draft
shows.

`read_only` loads as `workspace` with `ask_before_changes`
(`swage_config::validation::RETIRED_READ_ONLY_PRESET`). The release step
from 0.4.0 converts stored sessions and the limits held by their work.

A creation request may name `permission_preset` and `ask_before_changes`
(`permission_preset::{admit_start, finish_start}`). An agent caller is
refused (409) a preset freer than its own session's (`is_narrower_than`), or
`ask_before_changes: false` where its own session asks.
`unrestricted` over another default is taken only with
`permission_preset_confirmed`; without it the session starts under the
default and the switch is then requested as below, so a remembered answer
makes it and otherwise its question waits. A start under a named preset is
recorded as `start_under_permission_preset`, entity kind
`session_permission_preset`.

A new install asks the person how its agents run (`setup.rs`,
`GET`/`POST /api/setup`). At a first start, told by the audit trail holding no
`host` record, with no `permission_preset` in the install's `config.toml`,
the gateway records `setup_waiting`; the answer, or
`PermissionPreset::NEW_INSTALL` where it is skipped, is saved as the install's
security setting and `setup_answered` recorded. No agent answers it. The first
answer stands: a later one is refused with 409 and saves nothing. Both the
`GET` and the `POST` answer with `in_force`, the install's preset now.

`SessionPolicy` (`swage-tool/src/session_policy.rs`) applies it to every
call after the grants, through the `TurnCallPolicy` attached to the main,
plugin and nested Python dispatchers:

- A tool's `CallEffect` is `Observe`, `Act`, `Run` (shell,
  `python_execute`) or `Admit` (admitting code that runs outside the
  turn's sandbox in later turns, such as installing or enabling a
  plugin). With `ask_before_changes`, anything but `Observe` asks, whatever
  `skip_questions` says (`SessionPolicy::asks_each_time`), and the question is
  left with the person where nobody attends. The yes is to that call: a
  remembered answer does not cover it and the question offers `once` alone
  (`ToolDispatcher::asks_each_time`). An `Admit`
  call in a session that reviews calls is always treated as unconfined
  and asks, whatever the sandbox, unless a remembered answer covers it.
- If the configuration enables the sandbox but it cannot start, all three
  presets that review calls put `Act` and `Run` calls through review too.
  With the sandbox switched off in configuration (`enabled = false` under
  `[sandbox]`; `sandbox_enabled` in a Security settings request)
  no such question is added: commands run unconfined under the grants'
  ordinary review (`SessionPolicy::check_call`). Whether anyone attends the
  turn changes nothing there: an unattended call that is held leaves its
  question with the person (`waiting::leave`). Skipping questions leaves
  `ask_before_changes` in force.
- `unrestricted` turns the sandbox off for the turn (recorded as
  `SandboxDisabled`) and allows unanswered location reach, recorded
  as a `resource_decided` event with the decision `had`.
- Opening an address in the browser names its site, and `reach_site`
  (`tool/browser.rs`) decides it by the run's account (`TurnAccess::now`), as
  a shell command's `needs` is. A host in the browser's `allow_hosts` opens
  unless it waits for the person's yes. A remembered answer or a page the
  person handed back can also open the site. A run that can take the site
  has it, recorded as `taken`. One that has to ask puts a `site` question,
  left with the person where nobody attends.

  - **What is decided.** Each address a page's top-level document moves to:
    the one `browser_navigate` was given, a redirect, a form submission, a
    navigation on load. A frame's documents are decided only while a
    `browser_act` call runs, and a frame nested in a frame from another site is
    not. A request waits unsent for the answer and then goes on unchanged, a
    form's body included. A site decided or listed may be on this machine or a
    private network; a hop to any other also meets the address checks.
  - **A refused request.** The page keeps the document it had loaded, and the
    call that was running when the page asked fails. Where the refusal belongs
    to another call, to no call, or to a frame of a page the call opened, the
    call succeeds and the refusal is a note at the head of the next successful
    page read. A question that ran out of time reads as unanswered, one ended by
    stopping the turn as cancelled.
  - **With no call running,** a site not yet decided is refused.
  - **How long a decision lasts.** `browser_navigate` decides its site afresh,
    except the one the page already shows. A preset switch, or a change in
    whether anyone attends, has each site decided again, but for one the
    person handed back.
  - **The gateway's own port** on any address of its machine is always refused,
    whatever `allow_hosts` says, to pages, frames, scripts, images and popups. A
    WebSocket to it meets the gateway's same-origin check.
  - **While the person has the page** (`SiteGate::with_person`), nothing they
    open is asked about. The gateway's own address stays refused.
  - A remote device that runs the browser itself is not consulted.
- Where a session asks before changes, the judge does not stand in for the
  person's yes: a question in an unattended turn is left with the person.
- A nested Python call meets the gates a model's own call meets
  (`tool/nested_tool_runtime.rs`), independently of the answer to its
  `python_execute` call: grants, then, in a
  workspace turn that does not skip questions, a `tool_call` or
  `location` question of its own, raised through the turn's question gate
  (`ToolContext::ask`). A remembered answer covers it as it would a
  model's call. A location outside the grants
  (`SessionPolicy::unanswered`) is left with the
  person in an unattended workspace turn, and allowed and recorded as
  `resource_decided` (`had`) under unrestricted or when questions are
  skipped.
- Turns in Codex, Antigravity and Claude Code (`installed_program/`) follow the
  preset within the grants by one review (`installed_program/requests.rs`):
  each action a program asks leave for is judged as a call of the session's
  tools it amounts to (`ToolDispatcher::review_action`), `shell`,
  `file_read`, `file_write` or `file_edit`, and raises the same questions.
  What it needs besides is settled by [what a run may
  use](#what-a-run-may-use). Switching off the sandbox adds no
  review of its own. The session's other checks still apply, including
  `ask_before_changes` and any review of `shell`.
  - What **Codex** does without asking is confined to the reach of the
    session's own commands and to the actions whose tools (`shell`,
    `file_edit`, `file_write`) are granted, each for itself
    (`installed_program/codex/confinement.rs`; the table is under the
    [Codex provider](interfaces-and-tooling.md#codex)). With
    `ask_before_changes` its sandbox writes nowhere in the workspace and it
    asks about every command and patch, which the person may allow; with nobody
    to ask it has no commands and every patch is declined. No preset starts it
    without its sandbox, which under `unrestricted` holds nothing back.
  - **Claude Code** is started without tools of its own, so all it does is a
    call of the session's tools.
  - **Antigravity** asks leave for each action of its own. Its command counts
    as confined only where every root of the session is writable with nothing
    narrower inside it (`reach::holds_whole`) and the command does not ask to
    leave Antigravity's sandbox. Any other needs `unconfined`.

`GET`/`PUT /api/conversations/{id}/permission-preset` reads and switches it.
An agent reads the conversation's choice with `conversation`'s
`get_permission_preset` and sends both `preset` and `ask_before_changes` to
`switch_permission_preset`, keeping any value the person did not ask to
change. The [calling turn's limits](#what-waits-for-a-yes) decide whether
Swage asks before switching. The person's own switch to unrestricted without a
remembered answer raises a question the
session owns (`QuestionOwner::Session`, subject `unrestricted`, scopes
`once`, `everywhere`) and returns `confirmation_required` with its
`approval_id`; the read returns the same while it is open, and survives a
restart. It is answered through `POST /api/approvals/{id}` like any other
question: an allowing answer makes the switch (`permission_preset::decide`),
a refusal changes nothing and is recorded by the question's own state
change, and a switch to another preset meanwhile withdraws it. Each switch
is recorded with entity kind `session_permission_preset`, carrying the
confirming `approval_id`. `ask_before_changes` is optional on the `PUT`,
and absent means off after the switch; both responses carry it, and turning it
on stops the session's running work as a narrower preset does.

What an agent sets going is held to the choice, preset and
`ask_before_changes` both, that the agent runs under now. It is one half of
the limits that go with work; the other is what the agent could use when
it handed the work on, excluding answers for work saved to run again
([What a run may use](#what-a-run-may-use)),
and `HandedWork::take_up` (`turn/handed_on.rs`) is where the two meet, taking
the narrower. `work_behind::Behind::held_by` names the sessions whose choices
hold a piece of work: the one that set it going, and those that held that
one's own turn, so the limit carries to every depth.
`permission_preset::limit_of` reads the narrowest of them as they stand now,
or as recorded for a session since deleted. Work that 0.2.0 or an earlier
release recorded names no holder: its nearest session holds it, under the
choice that session had at the upgrade once it is deleted
(`release_steps/from_0_2_0.rs`, and `from_0_4_0.rs` for a preset since
retired). A saved workflow keeps the sessions whose agents wrote it
(`workflow_scripts.held_by_json`), and they hold every worker of its runs,
whoever starts them (`Dispatch::of_script`, `of_workers_run`). A recovery
bundle carries what holds a schedule (`work_behind::exported`). Loosening a session gives nothing more to
work it has already handed on.

| Work | Choice |
|---|---|
| A new delegated child, a conversation an agent opens, a schedule's fresh session | Scope default narrowed to the limit and to the limits the opening turn's own work came with, and stored (`for_session_opened_by`) |
| A schedule's script | As the session its schedule would open or continue (`turn::run_unattended_command`), and not stored |
| A continued named child, a message to another conversation, a schedule's continuation, a reply control an agent runs | The session's own narrowed to the limit for that turn or call, and not stored (`limit_in`) |
| A workflow worker | The limit itself, set again at every call |

A helper's session the person has switched keeps their choice against the
sessions it was started from (`holding`, `work_behind::started_from`), and so
does what it sets going. The switch settles how freely the helper runs; what
the starter was refused stays refused. Only a switch made on the session
counts, not the choice an agent opened it with. Work any other session hands
it is still held to that session's choice. A person who changes a schedule
lifts what an agent's hand in it held. A turn that runs
under less than its session's own choice is recorded as
`permission_preset_held` against the turn, with `session_preset`,
`session_asks_before_changes`, `preset` and `asks_before_changes`; a
schedule's script so held is recorded against its `schedule_run`. A switch to a
choice that allows less stops the session's running turn and the helpers that
turn started, and each record says a permissions change did. An agent
narrowing its own session leaves the calling turn running. Its next turn
uses the new choice. A switch that relaxes limits also leaves work in
progress under its starting choice.

### Skipping questions

`dangerously_skip_permissions = true` is a top-level key of `config.toml`,
written above the first table. It skips questions about approvals, locations,
sites and hooks. The allow list and its bundles set the
starting tools. Explicit denies and `ask_before_changes` still apply.

| File | Covers | Takes effect |
|---|---|---|
| The install's | Every session; a topic's or an agent's `false` does not undo it | When the gateway next starts |
| A topic's or an agent's | Sessions in that scope | At their next turn |

No tool and no Settings control sets it. `security_settings` answers it as
`questions_skipped`, and **Settings → Security** says **Questions: skipped**.

### Resolution order

For a registered tool in a gateway turn, follow these checks in order
(`swage-tool/src/dispatch.rs`, `ToolDispatcher::dispatch`).

1. A match in `deny` by name, bundle or glob refuses the tool under every
   preset. The dispatcher combines the turn's and installation's denials.
2. A name, bundle or `*` in `allow` gives a starting grant. A miss returns
   `PermissionDenied(NotAllowed)` from `check_permission`. Without a strategy
   that can obtain the tool, dispatch ends there. With gateway turn access,
   the call itself names the tool. The dispatcher checks what review the
   call would need with the tool added and calls `TurnAccess::have_tool`.
3. For a missing tool with no other restriction, `workspace` asks unless
   questions are skipped. The other presets can obtain it without that
   question. A refusal still blocks the call. Even a starting grant can
   require permission after access changes or when another run handed on
   the work (`have_granted_tool`).
4. Check the call itself. `ask_before_changes` requires approval for every
   non-`Observe` call. Otherwise, when the session [reviews
   calls](#what-waits-for-a-yes), apply `require_approval` by tool or bundle
   and the checks for the action and sandbox. A configured timeout and
   policy travel in `RequiresApproval.timeout_secs` and `timeout_policy`.
   Where a call review can ask for the tool too, one question covers both.
   An attended turn pauses. An unattended turn leaves the question with the
   person and proceeds without the call.
5. An allowed call still has to meet the checks for what it uses, including
   locations. See [decisions by a plugin](#requests-beyond-the-grants).

### Defaults

The file-config default (`ToolPermissionConfig::default()`, declared in
`swage-protocol/src/client/runtime_settings/tool_settings.rs` and
re-exported by `swage-config/src/model.rs`) is:

- `allow: ["*"]` — all tools permitted
- `deny: []`
- `require_approval: []` adds no tool reviews. The session's other checks
  still apply. A `require_approval` list at any configuration level
  replaces this list (`merge.rs`).
- Default bundles: `browsing`, `browser_actions`, `logins` (`login`),
  `scheduling`, `session-authoring`, `definition-authoring`, `configuration` (see
  [Configuration in conversation](#configuration-in-conversation)),
  `surfaces-read`, `surfaces-write`,
  `knowledge-read`, `knowledge-write`, `knowledge-curation`,
  `knowledge-citation`, `knowledge-orientation-curation`, `materials-read`
  (`material_read`), `memory-authoring` (`memory_save`, `memory_edit`,
  `memory_delete`, offered only in a conversation a person opened)

### What waits for a yes

**No limits** (`unrestricted`) itself asks nothing, even when an agent
changes the limits or the list of what waits. Swage tells the person what
changed afterwards where the change went through one of its own tools
(`tools_question::tell`). An edit of `config.toml` by a file tool or a command
raises no notice; it is recorded when the file is next read
(`read_security_settings_file`). A notice of a security save compares what is
written before and after it, and says which of it a restart has yet to load
(`wording::saved_security`). The separate `ask_before_changes` choice still makes
each change wait for the person's yes under any preset.

When the turn reviews calls, three things make a call wait, whoever attends:

- `CallEffect::Admit` (`Tool::effect`): the call opens something to later
  turns, such as attaching a folder. A resource tool lists such operations in
  its `admits`.
- `Tool::changes_limits`: the call changes what holds an agent. It asks
  each time (`Resource::is_the_limits`) and offers `once` alone. A resource
  tool names such operations in its `limits`. Where only what is stored tells
  whether a call does so, the review looks (`tools_question::changed_by`):
  `agent_definition` does so with a `create` or `delete` that changes the
  tools an existing agent of that id may call, or the tools of the
  conversations a deleted one left behind (`changed_tools`), and
  `task_definition` with an `upsert` of a task that exists. Such a call raises
  one question, in a session that asks before changes too, and its yes covers
  the change that the question named. If what is stored has changed by the time
  the call runs, so that it would leave other tools, the tool asks again.
- The list `waits_for_yes` (install, topic; `WaitsForYes` in
  `swage-protocol/src/client/resource.rs`): resources by their
  [`Resource`] name, or `private` for the private places together. Shipped:
  `administrator`, `unconfined`, `private`. `turn/access.rs::waits_for_a_yes`
  adds `the_limits()`, and with `administrator` the root sockets of Docker
  and Podman. A `folder:`, `site:` or `service:` entry names one such place,
  and takes precedence over grants. [Open command networking](#sandbox-configuration)
  cannot enforce a site restriction. Sites are compared by `site_host`, which
  drops a final dot and letter case and writes an address one way. A site in
  `tools.browser.allow_hosts` that is also listed is put to the run like any
  other (`Hop::decide`), and the network judge's yes is checked against the list
  as it stands once the judge has answered. A `tool:` entry is refused in favour of
  `require_approval`, and any other kind because nothing would hold an agent to
  it (`WaitsForYes::from_str`). A login's own mark says
  whether it waits (`LoginDetails::waits_for_yes`, read by `login::add_to`),
  so a login stored later under the same name takes over nothing. It is asked
  about where the secret would be resolved (`TurnAccess::sign_in_with`), with a
  `secret` question; a review of the call that asked just that is not repeated.

To list a thing, or a tool under `require_approval`, ends the yeses given
before (`turn/access/listed.rs`): each remembered answer that opens it is
forgotten, whole where it reaches wider than the topic whose list changed, a
yes left on its question for the work to use once is ended
(`end_unused_answers`), and a
turn that has it loses it at its next use. What is listed while a turn runs is
kept in `AppState::listed_meanwhile`, since the turn goes on under the
configuration it began with. A listed tool is met by
`TurnAccess::granted_tool_waits`, for a call of the session's tools as for what
a program does itself. A login's mark does the same for the login. A topic's
list ends a schedule's yeses only where the schedule runs in that topic. An
entry written into the file by hand counts as listed at the next save of any
security setting, or at the next turn, whichever is first.

A listed folder a turn could otherwise reach is masked, never also bound
read-only (`shut_what_waits`, `turn/sandbox_policy.rs`). Where the listed folder
holds services the turn may connect to, each of those sockets is masked and the
folder's ordinary files stay as they were. A turn whose own workspace is
listed starts in Swage's scratch folder (`WaitingFolders`,
`turn/workspace.rs`).

`RunAccess::asks` holds the list as a turn reads it. `RunAccess::apart` holds
the private places whether or not they are listed, so a folder around one
never opens it. One that is not listed is taken by naming it, under the presets
that take what they need.

### Tools a definition names without effect

A definition's `allow` list can name what another rule withholds. Each such name
is a `ToolWithoutEffect` `{name, reason}`
(`swage-protocol/src/client/context.rs`), listed once for every rule that has to
change before the agent starts with the tool:

| `reason` | Withheld by | Changed in |
|---|---|---|
| `not_allowed` | The installation's `allow` | Settings → Tools, **Tool allow rules** |
| `denied` | The installation's `deny`, by name, bundle or pattern | Settings → Tools, **Tool deny rules** |
| `withheld_by_file` | `[tools]` in the topic's or the agent's `config.toml` | That file |
| `installation_bundle` | Nothing: the name is an installation bundle, which a definition's `allow` does not read | The definition, naming the tools one by one |

`*` is listed where it gives none of its tools. A name the definition itself
denies is not listed, nor is anything for a definition without
`tool_permissions`.

| Where it is given | Field |
|---|---|
| `EffectiveAgentDefinitionResponse`, from the agent-definition list routes | `tools_without_effect`, omitted when empty |
| `agent_definition`'s `create`, `update` and `list` | `tools_without_effect`; where not empty, also `tools_without_effect_note`, which says why, where to change it and to tell the person |
| The turn's `EffectiveToolPermissions` in its context report | `without_effect`, omitted when empty |
| The orientation of a turn run under the definition | The section *Tools your definition names that you were not given* |

### Effect of a restricted allow list

When an agent definition sets `allow: ["tool_a", "tool_b"]`, the overlay
intersects with the config's default `["*"]`. With that default the agent
starts with `tool_a` and `tool_b`. With `allow: []` the agent starts with no
tools. Getting a missing tool by name is separate from permission to make the
call: only `workspace` with questions enabled asks before granting a
non-denied tool outside `allow`, while `takes_what_it_needs`,
`unrestricted_but_asks`, `unrestricted` and `dangerously_skip_permissions`
grant it by name without asking (unless it is in `waits_for_yes`, which still
waits under `takes_what_it_needs` and `unrestricted_but_asks`). Once granted,
the call still waits if the tool is in `waits_for_yes` or `require_approval`
and the session reviews calls, or — for any non-`Observe` call (not read-only
tools such as `file_read`) — whenever `ask_before_changes` is on.
`unrestricted` and `dangerously_skip_permissions` pass over `waits_for_yes`
and `require_approval`, whereas `deny` and `ask_before_changes` (for
non-`Observe` calls) still hold under every preset. A `deny` list withholds only the tools and bundles it
names, not tools or plugins added later.

## Dispatch-bound grant intersection

When an agent delegates a child, the child's effective permissions are the
intersection of its own config and every ancestor dispatcher's grants.

### Lineage

Each delegation adds the sender's agent id to `agent_ids` in the child's
dispatch bounds (`sessions.dispatch_bounds_json`; a workflow run's are
`dispatch_bound_agent_ids`). The bounds also carry the task definitions the
ancestors ran under and any tool list a workflow call gave. The child's
effective grants intersect its file config and definition with each ancestor's
resolved grants, those definitions and those lists. Further delegation carries
them all forward.

### Intersection mechanics

`apply_dispatch_bound` (`turn/configuration.rs`) operates on **expanded**
allow sets (bundles resolved to concrete tool names before intersecting,
preventing a shared bundle label from smuggling a wider definition):

1. **Allow intersection.** Both worker and bound allow lists are expanded
   through their respective bundles. Set-intersection produces the effective
   allow. A wildcard on either side defers to the other.
2. **Deny union.** The bound's denies are appended. A name in a task
   definition's `deny` that its own bundles lack stands for the
   configuration's bundle.
3. **Worker approvals.** The worker keeps its `require_approval` entries
   and their timers, including for tools outside the starting allow list.
4. **Bound approval carry-forward.** The bound's `require_approval` entries
   expand through its own bundles. Each tool the worker does not already
   review carries over with the worker's timeout defaults, even if the
   worker has to name it first.

### Audit record

`effective_tool_permissions_record` expands bundle labels in all three lists
and retains deny patterns.
`ToolDispatcher::enforced_approvals` supplies both the record's
`require_approval` list and the security record's approval list. It includes
registered tools whose calls the turn reviews, with their timers, and
configured entries for unregistered tools whose calls would be reviewed.
The test uses `Value::Null` for the arguments, so it cannot report every
action-specific review. With `ask_before_changes`, registered tools whose
effect then differs from `Observe` can appear even under `unrestricted` or
with questions skipped. For a turn that reviews calls, a sandbox that
failed to start also adds those tools. Disabling it adds no review.

```json
{ "sent": [...], "without_effect": [...], "allow": [...], "deny": [...], "require_approval": [...] }
```

`sent` lists the tools the turn's model was sent, by name, and
`without_effect` the [tools the definition names without
effect](#tools-a-definition-names-without-effect).

This record is attached to the delegated assembly report
(`DelegatedAssembly.report`) and emitted via the `ContextAssembled` server
event for audit and inspection. It is not injected into the child's model
context — enforcement is handled at the dispatch/permission seam via
`check_permission`, not via prompt text.

## Topic-targeted session creation

`CreateConversationRequest` (`swage-protocol/src/client/conversation.rs`)
carries `#[serde(deny_unknown_fields)]`. Its only fields are
`selected_model_id`, `agent_id`, `effort`, `permission_preset`,
`ask_before_changes` and `permission_preset_confirmed` (all optional). Any unrecognised field —
including `topic_id` — is rejected at deserialisation as a 422 error. This
is a structural guarantee from `deny_unknown_fields`, not a
topic_id-specific validation.

Topic-targeted creation uses a separate path-based endpoint:

```
POST /api/topics/{topic_id}/sessions
```

`handlers::conversations::create_topic_session` accepts the same
`CreateConversationRequest` body (or no body) and creates the session
directly in the named topic, returning 201 on success or 404 if the topic is
not found.

## Sandbox and approval flow

### Sandbox isolation

Sandboxing is on by default: eligible local tool calls run inside a two-layer
sandbox (`swage-sandbox`):

1. **Bubblewrap (bwrap)** — Linux namespace isolation (PID, mount, user, IPC,
   UTS, and the network unless the policy shares the host's), with
   `--die-with-parent`. The sandbox reads broadly and writes narrowly: the
   root is bound read-only, private paths are masked (SSH and GnuPG key
   material, cloud and cluster credentials, plaintext token files,
   package-registry tokens, keyrings, the gateway's data root), and the write
   set is the workspace (when its grant allows), a linked worktree's git
   metadata, temporary space, the shared caches under the home (where the
   tool's own variable puts them; created first where the tool is installed),
   attachments granted write, and locations a remembered answer allowed for
   writing. Of `~/.ssh`, `config`, `known_hosts` and the `.pub` files reopen
   read-only; the shipped skills' directory under the data root reopens
   read-only, as does each active skill's `skills/<name>` directory under the
   data root (`skill/files.rs`, `TurnSkillFiles::read_roots`; the file tools
   read the same set and refuse writes there). A grant naming the data root
   reopens it. The gateway's file tools hold the same line (`PrivatePlace`,
   `tool/workspace.rs`, from `masked_paths`): a path in a masked place
   resolves only through a granted root at or beneath that place, so an
   attached workspace that contains one raises a location question, whose
   prompt names what the place holds.
2. **Landlock** — kernel-enforced per-path filesystem access control,
   applied inside the child process with the same write set; everything
   else is readable and executable. Supports ABI 1 (Linux 5.13+), ABI 2
   (5.19+, adds `REFER`), ABI 3 (6.2+, adds `TRUNCATE`), ABI 4 (6.7+, TCP
   ports), ABI 5 (handles `ACCESS_FS_IOCTL_DEV`, never granted on writable
   paths, and on `/dev/pts` only where `SandboxPolicy::own_devices` says the
   sandbox has a `/dev` of its own; below it the device-ioctl restriction is reported missing), ABI 6
   (6.12+, scopes abstract sockets) and ABI 9 (7.1+, Unix sockets by path).
   Applies what the kernel offers on older ones. Restrictions are
   irrevocable within the process.

The policy is built per turn by `PolicySource::derive`
(`crates/swage-gateway/src/turn/sandbox_policy.rs`) and carried to the child
as `SandboxPolicy` (`swage-protocol/src/hosting/sandbox.rs`).

A running turn's policy follows the record
(`crates/swage-gateway/src/turn/sandbox_policy.rs`). The turn derives it
again at its first tool call after a change to the grants it is derived
from; where it comes out different, the turn's next call runs in a sandbox
started under the new policy, a Python worker takes the new policy at its
next start, and a `sandbox_policy_changed` audit event on the turn carries
the policy. Attaching or detaching a topic's folder, relinking it, changing
its trust and a turn's taking a folder are such changes. A turn keeps the
isolation it started at: a policy the sandbox cannot be started under again,
or that cannot be recorded, fails the call.

#### What a run may use

Everything an agent could use is a `Resource`
(`swage-protocol/src/client/resource.rs`): one named thing on one machine,
such as `folder:/srv/notes`. How a run stands towards one (`Standing`: has
it, can take it, must ask, cannot have it) is worked out in
`RunAccess::standing` (`swage-tool/src/run_access.rs`) from the run's preset,
whether it asks before changes, what the person refused, what waits for a yes, what the run was given and what
the run that handed it its work could use. With `asks_before_changes`, writing
any folder but the run's own must be asked for, on either side of a handover,
and reading is unchanged; the sandbox policy then mounts the workspace, the
shared caches and the temporary directory for reading alone. Code that opens something to a run
asks that rule and compares no preset or list of its own.

`TurnAccess` (`swage-gateway/src/turn/access.rs`) is the live account of one
turn. A call names what it lacks in `needs`, which the execution strategy
takes out before the tool sees the call; `TurnAccess::obtain` takes each thing,
asks for it, or refuses the call with none of it run. What a turn takes ends
with the turn. A refusal is a `ResourceRefusal` in the field `refused`, whether
it is a call's error or part of the result of a command that was stopped
(`TurnAccess::explain`). Beside it, `about_refused` says in words what the agent
does next (`swage_tool::run_access::about_refused`), which for a question left
with the person is what it does meanwhile. A question a tool put itself
(`ToolContext::ask`) and left with the person ends the call as
`ToolError::WaitsForYes`, whose words reach the model whole.

For a folder, a yes for `once` lasts until the turn ends, even if another
refusal prevents the command from running. For a login named by the command,
it allows only that command to fetch it (`LoginsOfOneCall`). The question says
how long the permission lasts.

A call that waits for a yes itself and needs something that waits too is one
question. Whoever asks about the call gets the question's context from
`ToolDispatcher::question_context`, or tells the call's `Admission` what it
needs, as `ProgramAction::tell` does. `TurnAccess::waiting_among` works it out,
each thing is kept with the question as an `AlsoOpens`, and
`AlsoOpens::said_with` puts it in the question's words. A yes marks them
allowed on the `Admission`, and `obtain` then gives them without asking, each
recorded as the person's answer for once. A thing that was listed, or a login
that was marked, since the yes is asked about after all. A longer yes remembers
the tool alone.

| Kind | How it is named | What opens it |
|---|---|---|
| `folder:` | In `needs`, of `shell`, `shell_read_only` and `shell_list_only` (`folder.read:` alone, as they write nowhere), `python_execute`, `file_write` and `file_edit`. A file tool that raises a location is answered by `TurnAccess::reach_place`: a folder to write in that was not named is refused with its name, since a path is easily mistaken | The sandbox policy, and `GatewayToolContext::taken_places` for the file tools |
| `folder.read:` | Nothing to name under `takes_what_it_needs`, where a command reads it anyway; otherwise by the file tool that reads there | The same |
| `tool:` | By calling it (`ToolExecutionStrategy::have_tool`), or in `needs`. It is offered to the model from the next round | The dispatcher |
| `site:` | The browser names the site it opens. `url_fetch` names local and private sites and those in `waits_for_yes`, redirects included. A command under `sandbox.network = "proxy"` names it in `needs` | The browser's site gate, `url_fetch`, the egress proxy. The gateway's own address stays shut |
| `service:` | In `needs`, by a socket's path or a folder of them | `SandboxPolicy::reachable_sockets` |
| `login:` | In `needs`, of `shell` and `python_execute`, for a login that waits for the person's yes; one the run already has is fetched without naming it | `TurnAccess::admit_fetch`, for a program that fetches it, and the browser as it types one |
| `unconfined` | In `needs`, for the one command or program | The execution strategy, which runs that call on the host |

In `needs`, `setting:` and `administrator` return `not_offered`. For
`sudo`, use [administrator_command](interfaces-and-tooling.md#administrator-commands).
It checks the specific command against `administrator` and any login
restriction, then runs outside the sandbox. Keeping `unconfined` or
`private` in `waits_for_yes` does not hold it back. Without `administrator`,
`takes_what_it_needs` and `unrestricted_but_asks` allow it unasked unless
another check applies, such as a marked login or a tool review.

A request explains `needs` whole in one of the tools it lists, `shell` where
that is one, and the others point to it (`run_access::explain_needs_once`).

A run starts with its workspaces, the answers the person gave, the tools its
configuration grants, and the entries of `tools.browser.allow_hosts`,
`sandbox.egress_hosts` and `sandbox.local_sockets`. Being given the home folder
for writing gives what programs keep there, the entries whose names start with
a dot and the files directly in it (`run_access::programs_keep`); each other
folder in it is asked for by its own name. A folder around a private place does
not open it, and neither does a folder around a socket that acts as root
(`ROOT_SERVICES`), such as Docker's.

Every decision is one `resource_decided` audit event on the turn, the same for
a command, a file tool and a program that runs the turn. Its metadata holds the
`resource` by name (null where a command was stopped at something it did not
name), the `standing`, the `decision`, the `scope` of a yes, `because` for a
refusal, whether the configured judge answered (`judged`), the `preset`, whether
`limits_handed_on` applied, the `tool` and the `call_id`. A review of a tool's
own call is recorded the same way, against the tool. The decisions are:

| `decision` | |
|---|---|
| `had` | Had only because of how the run runs; once for each thing in a turn |
| `taken` | Had by naming it, with nobody asked |
| `asked` | The person has been asked. What they said is an event of its own, so one with none after it is a question left waiting |
| `allowed`, `refused` | What was decided |

The limits go with the work an agent hands on. For work done once,
`TurnAccess::hand_on` gives the handing turn's whole account at that moment
(`limits_handed_on_json` on `turns`, `turn_queue` and `workflow_runs`).
For work kept for later (`schedules` and `workflow_scripts`), that column
keeps what the agent had without asking and references to remembered
answers. A one-time yes or a page handed back gives no access to later
runs. A conversation keeps no such limits, so a person who writes in it is
not held by them, and queued messages are drained into one turn only where
their limits are the same. `Limits` (`swage-gateway/src/turn/handed_on.rs`) is
the stored form and says how two accounts meet: the smaller of the two holds
where more than one agent had a hand in the work, and a person who changes a
schedule or a saved workflow lifts what it kept. A person's change that leaves
it as it was, and their resume of a schedule, lift nothing.

Limits are written with the thing they limit, in one transaction, and only over
the ones they were worked out from (`LimitsChange::Hold`). The store refuses any
other write as `StorageError::Superseded`, and the change is worked out again,
so two agents changing one schedule at once leave both their limits.

`HandedWork::take_up` is the one place a turn takes them up, and there they
meet what the sessions that hold the work are set to now
([Permission presets](#permission-presets)). It lowers the resolved
configuration the turn's gates read (the preset, whether changes wait, the
denied tools, the tools that ask, skipped questions), and the rest is decided by the turn's own
account, which carries the handed one as `RunAccess::handed_on`. The session
keeps its own preset. Code that starts a turn for an agent passes the caller's
`Limits`; `AgentCaller::limits` gives them to a tool or a route.

What the conversation doing the work was given is for the person's own work in
it, so each such thing stands as it would have for the run that handed the work
on. One that run could not have had for want of being given it, and that nobody
ruled out, must be asked for (`RunAccess::standing`), and what nobody can be
asked for is refused. That holds in each place that opens something:

| What the conversation was given | Where the work is held to the other run's account |
|---|---|
| A tool | Offered to the model as usual, and settled on its first call by `TurnAccess::have_granted_tool`, for a program's own actions too. A tool made for the turn alone passes. So does one the other run was given with its calls reviewed (`RunAccess::reviewed`): `HandedWork::take_up` lists it for review here. One in `asks` alone was never given, so it is asked for or refused |
| Folders to read and write in | `TurnAccess::folders` and `settle_places` |
| The folder the conversation works in, and the guidance and orientation drawn from its folders | `TrustedWorkspacePolicy::within` and, for a placed worker, `worker_placement_within`: one the other run could not read is left out, and the work is done in the session's managed scratch folder |
| Sites the person allowed, by an answer or by handing a page back | `reach_site` (`tool/browser.rs`) and `TurnAccess::reaches_site`, by the turn's account |
| `allow_hosts`, `egress_hosts`, `local_sockets` | `HandedWork::take_up` keeps those the other run had or could take. The browser forgets the sites it opened for the conversation's earlier turns |
| Commands outside the sandbox, their network, `allow_degraded_execution` | `HandedWork::take_up` takes the narrower |
| Stored logins | `login::hold_to`, over the account in `RunAccess::handed_on`, by each login as it stands: one the person keeps from any agent the work came through (`RunAccess::agents`) is refused, and one marked since (`RunAccess::login_marks`) waits for a new yes |
| Answers about one act of a tool, a skill or a secret | `HandedOn::leaves`, by the answers in `RunAccess::answers` |
| Files a schedule's gate looks at | `withheld_from_gate` (`schedule.rs`), which goes by the answers that stand for the schedule as the script and the agent do: shown as `unobservable`, and recorded as refused on the `schedule_run` |

What a program that runs the turn's model needs for its own commands and
changes is settled by the same account: its adapter turns what the program says
into resources and settles them through `ProgramAction`
(`turn/access/program.rs`). `judge_as_the_session_s`
(`installed_program/requests.rs`) works out all an action lacks before anything
is asked, has the question about the action say it, and has it once the action
is allowed. Where the session asks before changes, the question
about the action itself is what opens a place in the session's own folders
(`Reviewed::Next`), so the person is not asked twice.

A file tool runs in the gateway, so it reads the session's folders at each
call instead (`turn::session_folders`, kept on `GatewayToolContext::folders`):
the attached and trusted ones, or a placed worker's directory where
`reauthorise_session_worker_placement` still allows it. The turn's
configuration names those of its `allowed_paths` that can be taken away
(`AgentConfig::withdrawable_paths`), and a call's own context carries only the
others, so a location the person allowed keeps its place among them when an
attachment at the same path goes.

#### Refusing what acts as the person

A sandboxed process is kept from the gateway's API and from Unix sockets
served outside the sandbox, under every `sandbox.network` value:

- **Gateway port.** `AppState::gateway_port` is read from the bound listener
  and put in `SandboxPolicy::refused_ports`. On the host's network, Landlock
  handles TCP connect and grants every other port
  (`landlock.rs`, `allow_other_ports`), and a seccomp filter
  (`socket_filter.rs`) refuses what Landlock's port rule does not see: MPTCP
  and SMC sockets, `MSG_FASTOPEN`, `TCP_ULP`, `io_uring_setup`, i386
  `socketcall`, and system calls of an architecture the filter does not
  know. Under `proxy`, `EgressSetup::gateway_port` makes the proxy refuse any
  address of this machine at that port after resolving the name, whatever
  `egress_hosts` or the judge says, and connect to the address it checked.
- **Unix sockets.** `SandboxPolicy::reachable_sockets` lists what a turn may
  connect to: its workspace and attachments, the SSH agent (`SSH_AUTH_SOCK`
  and each `IdentityAgent` ssh's configuration names), the sandbox's own
  channels to the gateway, and `sandbox.local_sockets`. Of a listed folder that
  a mask hides, only the sockets are mounted (`reopened_sockets`), never its
  other files, and `TurnSandbox` starts a new sandbox before the next command
  once they differ, one made again at the same path included. One hidden by a mask
  or by the sandbox's own `/tmp` or `/dev` is mounted where it was, under the
  name it was listed by and the one its links resolve to,
  read-only but for the channels to the gateway. A process may make sockets
  and named pipes wherever it may write, so a file the gateway opens in a
  workspace is opened without waiting (`workspace::open_for_read`). `/tmp`, `/dev` and
  `/dev/shm` themselves are never mounted; naming `/tmp` opens the sockets
  in folders beneath it that the turn can already see. `local_sockets.rs`
  adds the system's name lookups. Landlock refuses the rest where it can
  (ABI 9 by path, ABI 6 for abstract sockets). On a kernel below ABI 9
  bubblewrap binds `/dev/null` over each refused socket found as the sandbox
  starts, and the command sandbox starts once more if one goes in between. `/run/user/<uid>` is masked
  whether or not the gateway has `XDG_RUNTIME_DIR`.

`tool/sandbox_refusal.rs` reads the result of a call that runs something
(`CallEffect::Run`), where a line of its output complains of a file or a
connection and is about a socket the policy refuses or the gateway's port. A
line that names nothing, such as `PermissionError: [Errno 13] Permission
denied`, is about what the call names; one that names another file or address
is not. `systemctl` and its like are known by how they say which bus they
missed. A failure with no complaint is not read as a refusal, except curl's
exit 7: told to be silent, it says by that alone that it could not connect.

- A socket is among the things the result's `refused` says were lacking, as is
  a host the recording proxy refused, for the call that names it. The host is
  read from the turn's `egress_connection` events since the call began.
- `sandbox_refused` says in words what `refused` cannot: the gateway's port,
  which nothing opens, and what the proxy answered.

A plugin's process is held by the same policy, derived as each call is made
(`TurnSandbox::process_placement`). A process running under another is started
again for the next call. Under `proxy` it has the
recording proxy a command has, and each connection is decided and recorded
under the turn that last called the process. When that turn ends, or another
calls the process, its connections are cut, and it has no network until it is
called again (`TurnEgress`, `EgressProxy::serve_under`). A process serves one
conversation, so no other topic's `egress_hosts` decide its connections.
A plugin tool call whose program throws is told of a host the proxy refused
since the call began, where the call's arguments or the failure name that
host, in the words `sandbox_refused` uses (`plugin/tool.rs`,
`sandbox_refusal::of_hosts_named`). That failure is one after the call ran.
A call that names no host it reached is not told, connections being recorded
for the turn and not for the program that made them.

A file tool refused before it writes, for a folder attached read-only or a
path outside what the session was given, fails as a call that did not run
(`ToolError::before_execution`, `tool/workspace.rs`).

`swage_sandbox::confine_process` applies the filter and the ruleset to a
sandbox child at the top of `main`, before the runtime starts a thread, since
both hold only the calling thread and what it starts. The host fallback
(`governed_command`) applies the same policy. A kernel that offers a
restriction and then fails to take it fails the sandbox's start. One that
does not offer it is a `HostSandboxGap` (`KernelRefusals::here()`). Startup
records every gap in the `host_sandbox_probed` event. `host_sandbox::limits`
finds those some turn's settings leave open, reading the install's settings
and each topic's and agent's file as a turn would: the gateway's port and
abstract sockets where a sandboxed scope's network is `open`, sockets by path
under any network, and all three where the sandbox cannot start, since the
fallback shares the host's network and hides nothing. The answer, worded once
in the gateway, is `HostSandboxResponse::limits`, shown by `swage gateway
start` and `status`, the log at start and the web UI's notice.

The driven browser runs outside the sandbox, so nothing it is driven through
may listen where a command can reach: Chromium is started with
`--remote-debugging-pipe` and no debugging port. `browser/devtools_pipe.rs`
joins the pipe to a loopback WebSocket that takes one connection, at a random
path, for the client library that needs an address.

#### Git, credentials and signing

Git in the sandbox runs on the operator's own system and global
configuration; command-scope configuration and repository selectors in
the gateway's environment do not cross. Authentication goes through the
operator's agent and helpers: `SSH_AUTH_SOCK` is bound in, and ssh reads
`/etc/ssh/ssh_config` and `~/.ssh/config` with every file they include
(`turn::dispatcher::ssh_configuration`, at most 256 files; private keys
excluded). An included file the gateway's user does not own would show as
owned by nobody inside the user namespace, which OpenSSH refuses, so it is
shown as a user-owned copy kept under `<data root>/sandbox/ssh-configuration`
(masked), refreshed with each policy. Over HTTPS the sandboxed
git's one credential helper asks the gateway (`git_credential.rs`), which
runs `git credential fill` on the host with the operator's helpers, never
prompting; a secret registered with the gateway is never an answer to git.
A sandboxed command fetches a stored login the run may use over the turn's
login socket ([Logins](interfaces-and-tooling.md#fetching-one-from-a-program)).
Cargo's home (`CARGO_HOME`, else `~/.cargo`) holds the Cargo caches
granted, `registry` and `git`, and its token files, which are masked;
the rest of it stays read-only. Commit
signing (SSH or OpenPGP) is forwarded to the host by `git_signer.rs`,
which signs with the operator's configured key and records each signing.

The execution boundary is selected before this sandbox path. When a session
targets a non-local device, tool calls go to that device. On a local device,
tools that require gateway state or host facilities execute directly in the
gateway process; tools with resolved secret parameters also stay on the host
so their raw values do not cross sandbox IPC. These host/device executions
are not confined by the bubblewrap and Landlock layers described here.

The bubblewrap child's environment is cleared and rebuilt from a named list
(see [Sandbox configuration](#sandbox-configuration)) plus what the policy
adds: `SSH_AUTH_SOCK`, `XDG_RUNTIME_DIR` as `/tmp/runtime`, and on the host's
network the proxy variables. Explicit names in
`sandbox.environment_passthrough` are copied when present, including provider
credential variables. Nothing inside the sandbox calls a model: the child
serves tool calls only.

### Sandbox configuration

| Option | Type | Default |
|---|---|---|
| `sandbox.enabled` | bool | `true` |
| `sandbox.allow_degraded_execution` | bool | `false` |
| `sandbox.network` | `"open"`, `"none"` or `"proxy"` | `"open"` |
| `sandbox.egress_hosts` | list of hosts (`*.suffix` allowed) | `[]` |
| `sandbox.local_sockets` | list of sockets or directories of them, absolute or from `~/` | `[]` |
| `sandbox.environment_passthrough` | list of variable names; read from the install's `config.toml` only, when the gateway starts | `[]` |

`network = "open"` shares the host's network, with the operator's proxy
variables. Swage cannot enforce `site:` entries in `waits_for_yes` on commands
with open networking. `"none"` leaves the sandbox its own network namespace.
`"proxy"` routes every connection through the gateway's recording proxy
(`swage-sandbox/src/egress.rs`, policy in `swage-gateway/src/egress.rs`).
Each is recorded as an `egress_connection` audit event. Where `waits_for_yes`
applies, only the person can allow a connection to a site on it, even if
the site is public or matches an entry in `egress_hosts` or `browser_hosts`.
For other sites, the proxy lets the turn reach hosts it already has and
refuses the rest unless a plugin selected for the `judge` slot allows them.

With no sandbox setting in the configuration cascade, per-turn sandboxing is
on (`SandboxConfig::default()` in `swage-protocol/src/client/settings.rs`). A
topic inherits sandbox settings from the global configuration; an agent can
override them. When `sandbox.enabled` resolves to `false`, local gateway turns
run unsandboxed without requiring `allow_degraded_execution`. The persisted
turn boundary is `SandboxDisabled`. The audit trail records each change to
the security checks, `local_sockets`, `egress_hosts` and
`environment_passthrough` among them, once, as a `configuration_change` event for
`security_settings` with the readings before and after as `prior_state` and
`new_state`: from a Security save (`action` `save_security_settings`), or,
for a `config.toml` edited by hand, when the gateway starts with the
install's edit or when the first turn or reply action builds its tools
under a topic's or agent's edit (`action` `read_security_settings_file`,
`source` `config_file`). Startup compares the install's checks in force
before serving requests. The tool build also compares those checks, the
non-general topic's overrides and the agent's overrides (except for the
reserved workflow identity). An unchanged restart adds no event. Each is compared with its last record, or, with none, with the
shipped defaults (install) or no overrides (topic, agent). A scope whose
settings do not parse is skipped with a warning and compared once they do.
Restoring a check is recorded the same way as relaxing it. No turn adds an
event of its own for a disabled sandbox; `Degraded` and
`execution_isolation_degraded` are kept for a sandbox that was meant to run
and could not.

No process the gateway starts for an agent inherits the gateway's environment,
sandboxed or not — a command, the Python worker, the driven browser, or the
operator's git credential and signing programs run for a sandboxed git. `codex
app-server` is the exception: it inherits the whole environment, and is told
to pass its own commands no more than a sandboxed command gets. Each of the
others gets the variables `constructed_environment`
(`swage-sandbox/src/environment.rs`) names: path, home, user, shell, locale,
terminal, time zone, temporary directory, the Cargo, Rust, Go, uv and npm
locations, the cache, config and data XDG directories, and git's configuration
selectors; the operator's SSH agent and proxy variables (a sandboxed command
is given the agent by its policy, and the proxy only on the host's network);
for a process on the host — the operator's own programs, the driven browser
always, and any command or worker with the sandbox off — also their session
bus, runtime directory and GnuPG home (`CommandPlacement::Host`); and the
names in the install's `sandbox.environment_passthrough`, read when the
gateway starts. A topic's or an agent's `config.toml` that sets that list
fails to load. Nothing filters that list: a provider key or the secret store's
key named in `environment_passthrough` reaches every such process, so they are
absent only while the install leaves them off it. An installed program that
runs turns on the operator's own account (`CommandPlacement::OperatorAccount`:
Antigravity, Claude Code) takes what a host process does without that list.

To turn sandboxing off for a topic, add this to its `config.toml`:

```toml
[sandbox]
enabled = false
```

Whether the machine can sandbox is found once per process, at startup
(`swage-gateway/src/host_sandbox.rs`, probe in `swage_sandbox::probe_host`):
bubblewrap on `PATH`, and able to start a sandbox with the namespaces and
mounts a turn's sandbox uses. Turns read that finding rather than probe again.
A start whose finding differs from the last recorded one adds a
`host_sandbox_probed` audit event. `GET /api/host/sandbox`
(`HostSandboxResponse`) carries the finding (`problem`, `detail`, `limits`),
the install's `sandbox_enabled` and `allow_degraded_execution`, and
`ssh_agent_empty`: `true` where the operator's SSH agent holds no key, `false`
where it holds one. The field is omitted when sandboxing is off, the sandbox
cannot start or no clear answer is available. Load a key with `ssh-add`.
Trust a new host from the operator's own shell because `~/.ssh/known_hosts`
is read-only in the sandbox.

For a sandbox startup problem, `swage gateway start` and `status` report
the cause. The web UI offers to disable sandboxing for the installation.

When `enabled` is true and the machine cannot sandbox, or a turn's sandbox
fails to start, the recovery path depends on the turn's attendance:

- **Attended turns** with `SessionPolicy::requests_sandbox()` true
  (`workspace`, `takes_what_it_needs` and `unrestricted_but_asks` with
  sandboxing enabled, even with questions skipped) pause with
  the `unsandboxed` question, naming what stops the sandbox and the ways out
  (make bubblewrap work and restart, or turn the sandbox off for the
  install). An approval is offered for the session and remembered there as
  a `SessionAnswers` cover of the `unsandboxed` subject: later attended
  turns in the session whose sandbox cannot start build the fallback
  without asking, and a turn whose sandbox starts still runs in it. Only
  the attended path reads the remembered answer, so it never lets an
  unattended or delegated build degrade. A refusal is not remembered,
  and the next turn asks again. The client may approve (the turn runs
  degraded) or reject (the turn is marked Failed, its failure saying the
  person declined); a question whose timer runs out is marked Expired and
  follows its timeout policy — `reject` fails the turn with a failure saying
  the question expired unanswered, `interrupt` interrupts it; a cancelled
  turn is cancelled.
- **Unattended turns** — the turn is blocked and marked Failed, its
  failure naming the same problem and ways out.
- **Delegations** — the child's build
  (`build_gateway_dispatcher_for_unattended_execution`) runs before any
  child turn exists, so a refused build rejects the delegation itself: an
  internal delegation returns the error to the sender's `delegate` call,
  and an external delegate message is marked failed. No child turn is
  created or marked.

Three outcomes are recorded differently. A refused setup records
`sandbox_setup_failed` (`record_sandbox_setup_failure`) and nothing ran. A
successful degraded build — the fallback permitted by approval or by
`allow_degraded_execution` — records `execution_isolation_degraded` before its
tools run; on an attended turn whose setup failed first, both are recorded.
Each build's records go to its `BuildAuditOwner`, which is not always the
session the build executes in: for a turn, its own session and turn; for a
delegated child, which executes with no session, the sender's session and
turn, with the child's `agent_id` in the metadata; for an external delegate
message sent without a sender turn, the message itself (`agent_message`
entity, no session); for a schedule's script, the `schedule_run`; for a plugin
reply control, the session.

`allow_degraded_execution = true` also opts in to unsandboxed execution
without the question, for both attended and unattended turns. Like
`enabled`, a topic's or agent's layer can set it, and the turn follows its
resolved value. The degradation is recorded in the audit trail regardless
of how it was authorised.

`python_execute` is registered wherever `tools.python_execute.enabled` is
true. Its worker takes the boundary the turn's commands run under
(`WorkerBoundary`): inside bubblewrap under the turn's policy; in the
permitted fallback, through the governor (`swage_sandbox::governed_command`)
that the shell and plugin processes also start under; and plainly on the host
only where the turn's sandbox is switched off. The governor applies the
policy's writable paths as Landlock rules, restricting the access rights the
running kernel's Landlock ABI supports (`swage_sandbox::landlock`); on a
kernel without it, `LandlockRuleset::apply` returns `Unavailable` and the
command runs with no confinement, which an approval to run without the sandbox
accepts. The fallback has no mount layer, so masked paths stay readable (the
degraded record's `unmasked:` list), and it shares the host's network whatever
`sandbox.network` says: under `proxy` only programs that honour the proxy
variables are judged and recorded. Where no Python runtime resolves or the
worker pool cannot start, no turn is offered the tool
(`PythonExecuteTool::cannot_work_here`), and a call to it refuses with the reason.

### Requests beyond the grants

With the built-in `judge`, a file request that needs approval goes to the
person. Unattended work continues without the call. The installation’s
`[judge]` table accepts the old string `model` and has no effect. Omit
`judge` from settings API writes.

An enabled plugin selected for the `judge` slot can decide a file request
outside the grants or a connection the proxy would refuse. The person's
list takes precedence. Nested Python calls and turns with
`ask_before_changes` do not send file requests to the plugin. Selection at
`slot.judge` follows the session’s variant. Newly enabled revisions cannot
take over during a turn. See [Turn graph](interfaces-and-tooling.md#turn-graph)
for plugin selection and the `judge` contract.

An attended file request goes to the person unless the plugin answers
confidently. Unattended calls and connections require an explicit allow.
A decision covers one request and is recorded before use as a
`request_judged` audit event with the reach, arguments, reason, verdict,
confidence and plugin name.

### Questions and remembered answers

A gate that needs the person raises a question: the turn pauses and an
`ApprovalRequest` row and an `approval_required` event carry it to the
connected client. A question's owner (`QuestionOwner`, flattened into
the question as one key) is a turn (`turn_id`), a plugin reply action
(`reply_action`: `invocation_id` and `message_id`), or a session
(`session_id`), for a decision held with the session and answerable with
no live waiter, such as the confirmation of a switch to **No limits**
(`permission_preset.rs`), or any question left with the person
(`question/waiting.rs`); only a turn-owned question suspends a turn. A
reply action's `tool_call` and `location` questions are
raised by `plugin/reply_control/action.rs` and wait beside the
conversation's turns without pausing them. Question and answer types are
defined in `swage-protocol/src/client/question.rs`.

A question has a **subject** (`QuestionSubject`), the one thing asked about:

| Subject | Asked about | Scopes an allowing answer may take |
|---|---|---|
| `tool_call { tool, action }` | A call of a granted tool that needs review: `require_approval`, a hook's request, an `Admit` call, or an `Act` or `Run` call outside a sandbox that is enabled. `tool` is the registered name; `action` is present only for a tool asked about one action at a time | every one |
| `tool_version { tool, arguments_hash, digest }` | A call bound to what the tool inspected. For a plugin install this covers the package and the changes shown to the person. Timed by the `tool_call` table | every one |
| `location { path, access }` | A directory outside the granted locations, for `read` or `write`: the requested directory, or a file's parent (`tool/workspace.rs::approval_root_for_request`); a private file the parent's answer would not open is named itself | every one |
| `skill { name, directory, digest }` | In a sandboxed turn, a call that needs review and either loads a named skill through `skill_activate` or is a `shell` call running a script of an active skill directly (`skill/trust.rs`). `directory` is the skill's directory under the data root; `digest` is the SHA-384 of the whole bundle as it was asked about; the copy that runs is checked against it. Timed by the `tool_call` table | every one |
| `secret { secret_id, name, site }` | A call that needs review and would hand a stored secret to a website: `browser_act` typing a `secret://` reference. `site` is the origin of the document holding the field. A secret whose scope does not cover the site is refused with no question ([Where a tool may use a secret](interfaces-and-tooling.md#where-a-tool-may-use-a-secret)). Timed by the `tool_call` table | every one |
| `site { host }` | Driving the browser on a site | every one but `once` and `topic` |
| `resource { resource }` | Anything else an agent names and does not have: something on the list, or a change to what holds agents, which offers `once` alone | every one |
| `schedule_needs { schedule_id, needs }` | What the runs of a schedule will need, asked as it is made (`question/for_schedule.rs`). One yes is remembered as an answer for each | `schedule` |
| `keep_change { change }` | Whether a change to the model, what it depends on, or the voice stays (`question/keep_change.rs`). A no, or ten minutes without an answer, undoes it | `once` |
| `sign_in { site, session_id }` | The person using a page of the agent's browser themselves (`browser_hand_over`). `session_id` is the session whose page it is. Raised under every preset, answered by closing the page ([Pages the person uses](interfaces-and-tooling.md#pages-the-person-uses)), never remembered. Timed by the `site` table | `once` |
| `unsandboxed` | Running the turn's commands without the sandbox | `session` |
| `unrestricted` | Switching the session to **No limits** | `once`, `everywhere` |

For an administrator command, the subject is `resource` with item kind
`administrator_command`. A remembered answer can select the wider subject
from `alternatives`. For `schedule_needs` that widens each command to any
command for its destination and login, preserving other needs. See
[approval decisions](interfaces-and-tooling.md#stream-a-conversations-events).

`tool_call` and `location` are raised by the agent's gates
(`handle_approval_gate`), `secret` or `skill` in place of `tool_call` where
`ToolExecutionStrategy::review_subject` names one, and `unsandboxed` by
`turn/sandbox_approval.rs`, which reads its remembered answer before it asks.
`site` is raised by any browser tool whose page moves to an undecided site,
`sign_in` by `browser_hand_over`, and `unrestricted` by a preset switch. A
running tool may raise any subject but `unsandboxed` and `unrestricted`
through `ToolContext::ask`.

A call's `tool_call` subject is made in one place,
`swage_tool::approval_subject::approval_subject`, from the tool and the
arguments the review saw (after any hook rewrite and `Tool::normalise_call`).
A tool is asked about as a whole unless it names the argument that says
what a call does (`Tool::approval_action_argument`); each value of that
argument is then a subject of its own, under the same registered name.
`ToolDispatcher::dispatch` hands the subject on in
`ToolError::RequiresApproval`, and the agent loop, a Python program's
nested runtime and a plugin's reply action ask about that subject; a
pre-tool hook's request, which precedes dispatch, takes it from
`ToolDispatcher::review_subject`. Either route can narrow the subject to a
`secret`, `skill` or `tool_version`. The tool’s `approval_note` appears beneath
the hook’s prompt. For `tool_version`, the note and digest come from the same
inspection. Only the internal `swage_hook::HookOutcome::RequestApproval`
can request that review. A plugin’s `tool_call` hook can continue, rewrite
or veto the call (`CallHookDecision` in `swage-tool/src/dispatch.rs`).

The scopes are `once`, `session`, `schedule`, `task`, `topic`, `agent` and
`everywhere`. `schedule`, `task` and `topic` are offered only where the work
has one (`QuestionPlace`); in a schedule's run `schedule` stands first and
`session` is not offered. The question
is raised with its offered scopes (`QuestionSubject::offered_scopes`), the
card shows exactly those, and a decision with any other scope is refused
before it settles, leaving the question open.

An allowing answer with a scope other than `once` is remembered
(`RememberedAnswer`): the subject as asked, and the sessions it applies to
(`RememberedFor`: one session, schedule, task, topic or agent, or
everywhere). A refusal is never remembered, but a question refused or expired
may be allowed later (`waiting::allowable_after_all`):
`GET /api/approvals?refused_in={session_id}` lists those of a session and
`POST /api/approvals/{id}` allows one. `asked_in_turn` says which turn's call
met it. `GET /api/approvals?refused_to_schedules=true` lists the latest one for
each thing a schedule asked for and does not have (`for_schedule::refused`).
`agent_id` narrows either listing, as it does the one of what waits. A
question withdrawn, since it asks for nothing any more, offers no scope and
cannot be allowed. Remembered answers of every kind are rows of the
`remembered_answers` table, written by `question::remember_answer` in the
gateway and audited as `answer_remembered`; `forget_answer` removes one, with any single use left of the yes it came from, and
audits `answer_forgotten`. `GET /api/remembered-answers` lists every one,
`GET /api/topics/{id}/remembered-answers` those given for a topic and for
each session in it, and
`DELETE /api/remembered-answers/{id}` forgets one; the Security panel shows
the list (`RememberedAnswers.svelte`), in the words `question-words.ts`
gives a subject and its reach, which `QuestionAnswers.svelte` shares. A session answer goes with its session and
survives a gateway restart.

A remembered answer covers a later question only by the subject's own rule
(`QuestionSubject::covers`), and never a question of another kind:

- a `tool_call` answer covers the same tool and action. An answer for a
  whole tool never covers a question that names an action, nor the reverse.
- a `tool_version` answer requires the same tool, canonical arguments and
  inspection digest, even when the answer is remembered everywhere.
- a location answer covers the directory and its contents for the given
  access. `write` includes `read`. A read grant alone never allows writing.
  A remembered `write` grant for the home directory covers writes to files
  directly in it and under dot-prefixed directories.
  Name ordinary subdirectories such as `~/Documents` separately for writing.
  Private places still require their own grant. See [What a run may use](#what-a-run-may-use).
- a site answer covers that host;
- a skill answer covers a question about the same skill `name` and
  `directory`, whatever has changed in the bundle since;
- a secret answer covers the same secret on the same origin, and no
  `tool_call` answer covers a `secret` question;
- the sandbox answer covers the sandbox question;
- the unrestricted answer covers the question that confirms a switch to
  **No limits**.

A turn applies remembered answers in three places. When it is configured,
`SessionAnswers::load` reads those that apply to the session: a tool they
cover as a whole leaves `require_approval`
(`SessionAnswers::cover_every_call_of`), and a location allowed for writing
joins the allowed paths. A tool asked about by action or version stays in
`require_approval` whatever is remembered. Its calls are checked against
the answers once the subject of each call is known. Work with
no session of its own when it is built, a delegated turn's, reads those given
for its topic, agent, task and schedule and for every session
(`question::place_without_session`, `SessionAnswers::load_at`), never one given
for a single session. A schedule's script reads those of its session with the
schedule's added. When its sandbox is built, every remembered
location is resolved as the file tools resolve it
(`grant_remembered_locations`, through
`swage_tool::filesystem_authority::FilesystemAuthority`): mounted for
reading, and writable only where a write answer or writable attachment
reaches it and no read-only attachment at least as specific holds it. A
deeper trusted writable attachment can grant writes inside a read-only
parent. An answer for a parent never reopens a masked place inside it, while one naming
the masked place does; a placed worker takes none. Every read-only
attachment, trusted or not, inside a writable mount is then mounted
read-only over it (`FilesystemAuthority::sandbox_mounts`), as the file tools refuse
a write there. While it runs,
`TurnApprovalScope` holds the same subjects plus any answer given with a
remembered scope during the turn. A location gate resolves its subject
through `FilesystemAuthority` too: the tool's `RequiresLocationApproval`
carries `within_private`, the deepest private place holding the path, and
an answer outside it does not pass the gate. A Python program's nested call
resolves the same way (`question::remembered_location_root`). A location
allowed for reading is therefore passed at the gate for a read and asked
about again for a write.

Every question is in the audit trail from the moment it is asked: inserting
its `approval_requests` row writes a `question_asked` event carrying the
subject, the offered scopes, the call's tool and arguments, the prompt and
any timer; its settlement follows as a `state_transition`. The conversation
card and **Waiting on you** in **Activity** both show the call's
arguments and offer exactly the question's scopes, and the conversation's
composer and Stop stay usable while a question waits.

The gateway words each question (`question/wording.rs`,
`ToolExecutionStrategy::question_in_words`): its first line is the question,
naming the topic, secret, agent or folder as the person knows it, and the
lines after it say what would change. The page keeps the raw call in a
closed `<details>`.

### Questions that wait, and answers in words

| When | What happens |
|---|---|
| An unattended turn needs a yes | `waiting::leave` stores the question owned by the conversation the work belongs to, sends it to every open view and linked chat, and the call returns with status `waiting`. The question keeps its timer. The same call tried again, or a schedule's second run, finds the first question and puts no other |
| The person steers while a turn waits | `waiting::let_go` hands the question to the session and the turn goes on. Queue leaves the turn waiting |
| The gateway stops | `waiting::keep_through_restart` does the same; `unsandboxed` and a turn's hook questions expire instead |
| The answer comes | A one-time yes to a folder or local service a turn asked about goes to the turn started by that answer. `validity::for_resumed_turn` takes the question id from the admitted platform input. `use_answer` leaves those answers alone and matches a call's own yes by its arguments. A yes for longer to a question that said it opens more is remembered and kept on the row too, since only the tool is remembered. Both paths record which turn spent the answer (`answer_used`). Only a call that did not run gives its answer back |
| The answer is stored | `follow_up_due` is set in the same write, and `waiting::follow_up` does what follows: it queues a platform message that starts the work again, in the thread of the turn that asked (`QuestionPlace::turn_id`, `waiting::thread_of`), says a no in the conversation, or undoes a change nobody kept. A failure is tried again, and `deadline::restore_timers` does what a stopped gateway had not |

In the browser, the person answers on the question itself. A question a turn waits on comes before one the conversation keeps,
then the first asked takes precedence (`in_words::open_in`). `unrestricted`
is answered in the control that raised it, never in words.

In a linked chat, a reply that could answer several open questions allows
nothing. Swage asks which question the person means and offers an explicit
choice in that chat. A Telegram reply names the exact message it answers.
Any question number in the reply must agree. Without either reference, a
later question closed elsewhere still blocks an answer to an earlier one,
even after another question was answered in this chat. One reply answers
at most one question, however often the inbox is read.

A person's message that is an answer and nothing more is taken as one
(`question/in_words.rs`) on WebSocket sends that allow answers, from a channel and from
transcribed speech, never from `POST /api/turns`. The client is told with
`message_answered`. A bare yes or no goes to the agent instead where the
agent's latest reply in the message's thread asks something the person has
not answered, wherever in the reply it does, unless a turn of that thread waits on a question of Swage's
(`in_words::waiting_agent`). An answer to a question that ran out in the last ten
seconds is refused and goes to no other question, and so is a yes for whom the
question shown cannot be allowed for: the person is told what it does take. An answer given after
work was handed on reaches it: `RunAccess::handed_on_at` is compared with when
the answer was given, and where two accounts have met it is the later of their
times. An answer given to a schedule reaches the schedule's runs whenever it was
given: `Limits::for_schedule` names the schedule in the limits a run takes up,
and `RunAccess::hand_on` leaves the name out, so work the run hands on, or an
agent's message into the same conversation, has only what its sender had
(`question::Given::reaches`). When a new run starts, `for_schedule::limits_now`
and `EffectiveWorkflow::hold` apply remembered answers still in force where the
run works, including those that reached the maker and those given later. A
workflow's workers can each be another agent on another task, so an answer for
one of those is looked up as the worker starts (`Limits::for_worker`). Remembered
answers that cannot be read start nothing and change no stored limits
(`SessionAnswers::read_at`). Forget takes an answer away
from future runs. A run already under way, even one parked, keeps the
limits it started with, and asks again for what it had only by that answer.

A schedule has one open `schedule_needs` question at most. `for_schedule::ask`
replaces it, in one write, by one with everything still asked for whenever the
schedule's needs, message or script change, and deleting the schedule withdraws
it. What it asks for is what a run would have to ask for if it began then
(`schedule::access_of_runs`), its maker's limits included. An agent that changes
a schedule's message, script or check leaves its answers standing, and
`for_schedule::say_kept` says so in a conversation and its linked chats, with
the new script and what of the check changed (`wording::check_changes`).
`notice::conversation` picks the conversation: the one making the change, else
one the schedule continues or came from, else one opened for the schedule and
named by its `schedule_told_in` audit event, which later notices use again. A
change through the API is the person's own and is told nowhere, since the
Schedules page shows all of it.

An undo puts back each value that nobody has set since the agent did, and it is
over for a value as soon as that value is put back, kept, or set again. The
`unsettled_changes` table holds this rule: one row for each value an agent
changed that nobody has settled, with what it was before the first such change
(`was`), what the agent made it (`made`), the conversation asked and the
question that asks. The values are `keep_change::Way`:

- the default model, with whose choice it was and the default provider beside it;
- each voice setting;
- a provider's connection, which is its protocol, API, adapter, address and key
  reference as one value, so that a key never goes back beside an address it was
  not given for;
- the provider and the model behind a model's name;
- whether a model is there and offered;
- the model of one conversation, with the effort chosen for it.

A change of a provider or a model is asked about where an answer depends on it:
for the default model, the model chosen for the conversation the agent works in,
and what an unsettled change goes back to.

| What happens | What becomes of the rows |
|---|---|
| An agent saves | A value with a row keeps its `was`; another takes what stood just before. They belong to the new question, and an earlier question asks only about what it has left, by its own deadline. A value that is again what it was has none |
| Anybody else sets the value | Its row goes, also where they picked what the agent had. Only what the request names counts, or what the save changed (`named_in`, `named_on_a_page`) |
| Swage follows a listing or a model check | `made` follows; nothing is settled |
| A yes | The question's rows go in the write that stores the answer |
| A no, or time up | Each is put back by itself under the settings writer lock, and the rows go in the write that keeps the outcome in the question's `context`. A value no longer as `made` is left alone. Telling the person can be tried again after a restart; the undo is not |
| The conversation or topic is deleted | The rows lose their question and are undone after the deletion, which they cannot stop. What stays is named in `changes_kept` of the deletion's answer |

`keep_change::Save` wraps every save of the settings and `ModelChoice` every
choice of a conversation's model. An agent's save writes its rows before
anything else, marked `being_saved`. One still marked when the lock is free was
left by a gateway that stopped before it could ask, and
`undo_what_nobody_can_answer` puts it back as the gateway starts. A change whose
question cannot be put is undone at once and the agent told. An agent's new key
for a provider that is asked about is stored as a new secret
(`Save::keeps_the_key_of`), so the earlier reference can go back. No row holds a
key's value. A row holds the provider's whole address, as `config.toml` does,
and the question shows its server alone.

The question goes to the conversation the agent works in, or to a linked chat
where the change is to that chat's model. A change to the model of any other
conversation is asked about only where a question about that model is open
already.

### Timeout and rejection

| Setting | Default |
|---|---|
| `hitl.timeout` | absent: no timer, a question waits until answered |
| `hitl.timeout_policy` | `"reject"` |
| `hitl.<kind>.timeout`, `hitl.<kind>.timeout_policy` | taken from `hitl` |

`<kind>` is a `QuestionKind`: `tool_call`, `location`, `site`,
`unsandboxed` or `unrestricted` (`[hitl.unrestricted]` times the
session-owned confirmation of a switch to unrestricted). `HitlConfig::timer_for` resolves a kind's timer; a gate
with a timer of its asker's (a tool's `require_approval` entry, a hook's
request) uses that one (`Agent::question_timer`). A question with no timer
is stored and sent with no `timeout_at`, and its gate waits until it is
answered or the turn is cancelled.

A question its turn was stopped before it was answered is settled `Expired`
with a reason saying who stopped it. The person's Stop (`turn::cancel_turn`),
holding the session's turn slot, writes "stopped by the person" to each
pending question owned by that turn (`record_questions_stopped`, owner
`QuestionOwner::Turn(turn_id)`) and only then cancels the turn's token, so
each question's one change of state, and the audit event it raises, carries
the reason that ended it. A reason already written is kept:
`record_turn_questions_stopped` and `update_approval_state` change only a
pending row. Where nothing else wrote one (a delegation's cancel, shutdown, or
a Stop whose listing or write of the questions failed, which is logged and not
retried), the agent's approval gate writes `WORK_STOPPED_REASON` ("the work it
was about was stopped before it was answered"), as it does for a question an
installed program stopped waiting on while its turn went on. The question
about running without the sandbox (`turn/sandbox_approval.rs`) is settled by
its own gate, with the reason the Stop gave (`stop_reason`), else "The gateway
shut down while the turn was running." at shutdown, else "turn cancelled". An
agent's Stop reads "stopped by <agent id>, from another conversation".

Per-tool overrides use an object entry in `require_approval` instead of a
plain string:

```toml
[tools]
require_approval = [
  "file_write",
  { tool = "shell", timeout = 600, timeout_policy = "interrupt" },
]
```

The object form accepts `tool` (required), `timeout` (seconds), and
`timeout_policy` for individual tools. The same two keys, `timeout` and
`timeout_policy`, set the `[hitl]` and `[hitl.<kind>]` defaults; neither
place reads a `timeout_secs` key.

**Timeout policies:**

- `"reject"` (`ApprovalTimeoutPolicy::Reject`) — treat timeout as rejection;
  the agent receives feedback and the turn continues. For an `unsandboxed`
  question a rejection settles the turn `Failed`, whether answered
  (`SandboxDegradationApproval::Rejected`) or timed out (`Expired`). For a
  reply action's question it fails that one call.
- `"interrupt"` (`ApprovalTimeoutPolicy::Interrupt`) — mark the turn as
  Interrupted; no further tool calls or completions are issued. For a reply action's question it ends the action
  as `interrupted`.

At startup `shutdown::recover_expired_approvals` leaves each question a turn
still waited on with its session and sets the turn `Interrupted`. A question
whose `timeout_at` has passed, one a hook asked, one about running without
the sandbox and a reply action's expire instead.

## Context configuration

The `[context]` section of the configuration cascade (Global → Topic → Agent
`.toml` files) governs context assembly and compaction.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `assembly` | string | `"default"` | Named context assembly to use |
| `alternatives` | array of strings | `[]` | Named assemblies registered as hidden alternatives; selection records the chosen name locally |
| `timeout` | positive integer | `5` | Assembly timeout in seconds |
| `budget` | integer or absent | absent | Context token budget; must be positive when set |
| `compaction_threshold` | `{ messages = N }` or `{ tokens = N }`, or absent | absent (automatic) | Size past which a turn's context is compacted; `N` must be positive |
| `diagnose_failures` | boolean | true | Whether repeated failures trigger diagnosis and replacement of older messages |
| `diagnosis_reader_model` | string or absent | absent (session's own model) | Model entry or alias for the diagnosis readers during wall succession |
| `diagnosis_synthesis_model` | string or absent | absent (session's own model) | Model entry or alias for the diagnosis synthesis during wall succession |

Every key cascades: a topic file overrides the global, an agent file overrides
the topic. Settings saves reject an invalid `compaction_threshold`
(non-positive count), and a change that leaves `diagnosis_reader_model` or
`diagnosis_synthesis_model` naming no model, a switched-off one or two
providers' models. A name that already matched nothing passes, and is reported
when a diagnosis runs.

## Voice configuration

The `[voice]` section configures speech transcription and synthesis.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `provider` | string or absent | absent | Provider id whose audio endpoints serve voice. Absent: the one configured provider whose protocol has OpenAI's audio API (`openai`, `openai-responses` or `openrouter`) |
| `transcription_model` | string or absent | absent | Model id sent to the voice provider's `/audio/transcriptions` endpoint |
| `speech_model` | string or absent | absent | Model id sent to the voice provider's `/audio/speech` endpoint |

Voice uses the voice provider's OpenAI-protocol audio endpoints
(`voice_provider` in `startup.rs`). The default model and provider never move
it, and it never uses the chat model. Speech stays unavailable until a `POST
/api/voice/speech` request succeeds, and again after one fails. When a
capability is unavailable, `GET /api/voice/capabilities` returns an
`unavailable_reason` naming what to address (see [Interfaces and tooling —
Voice capabilities](interfaces-and-tooling.md#voice-capabilities)).

Config example:

```toml
[voice]
provider = "openai"
transcription_model = "whisper-1"
speech_model = "tts-1"
```

The provider and both ids can be edited in the web UI under **Settings → Voice**; a save
applies without a gateway restart.

## Experimentation controls

The `[experimentation]` section governs hidden runtime variant selection —
alternative implementations behind stable surfaces, selected per session and
recorded in the audit trail.

### Selection lifetime

On first use, the gateway selects and records the session's variant for that
location: with no `forced_variant`, each registered variant and the default is
equally likely, drawn from the session's id and the location. Experimentation
is on as shipped. It reuses the recorded choice on later turns. If the record
cannot be read or written, the default serves. Configuration changes — the
global switch, a location's `enabled` flag, a `forced_variant` — bind only for
sessions that reach the location after the change; a session that already
recorded a selection keeps serving it.

### When changes take effect

The Settings save route does not include experimentation fields, so changes
are made by editing `config.toml`. Restart the gateway to apply them:

- **CLI / systemd:** `swage gateway restart`.
- **Desktop app:** quit and reopen the app.
- **Standalone process:** stop and start the process.

Only the global layer needs the restart: its `config.toml` and `instructions/`
are read when the gateway starts, and each turn takes the running
configuration's instructions as given. A Settings save writes and applies only
the settings it changes; other hand edits to the file wait for a restart, as a
saved provider call wrapper placement does (`restart_required`). A topic's or
agent's `config.toml` and `instructions/` are read at each turn and overlaid
on the running configuration, so an edit there applies to the next turn under
that scope, in every session alike, with no restart.

### Global switch

```toml
[experimentation]
enabled = true   # default; set to false to disable all variant selection
```

When `enabled` is `false`, every location returns its default variant to
sessions that have not already recorded a selection, and records the
decision as `disabled`. No new alternative is drawn or forced.

### Per-location controls

Each location has its own `enabled` flag and an optional `forced_variant`
pin:

```toml
[experimentation.locations."context.working_norms"]
enabled = true
forced_variant = "family-fallback"
```

- `enabled` — defaults to `true`. Setting it to `false` disables variant
  selection for this location only; the default variant serves and the
  decision records as `disabled`.
- `forced_variant` — pins this location to the named variant for every
  session that reaches it after the change.
  The variant must be registered at the location's choice point; an
  unrecognised name is refused. The decision records as `forced`. Omit or
  remove the key to return to random selection.

The shipped locations:

| Location | What it changes | Variants, the default first |
|---|---|---|
| `context.assembly` | How a turn's context is put together | The assembly `[context] assembly` names, then those in `[context] alternatives`: see [Alternatives](#alternatives) |
| `context.working_norms` | The working-norms text a model is given | `authored-v1`, `family-fallback` |
| `context.tool_offer` | How much of the tool list a [new conversation receives](#what-a-conversation-opens-with) | `discover`, and `in-full` once the location has an entry of its own |
| `context.opening` | Whether a conversation goes on [opening as it was first sent](#what-a-conversation-opens-with) | `kept-as-first-sent`, and `built-each-turn` once the location has an entry of its own |
| `context.material_quoting` | How much reference material a turn quotes whole | `short-whole-v1` |
| `task.prompt` | The prompt of a task definition, in a session that runs one | `definition` |
| `prompts.memory_curator` | The memory curator's instructions | `default` |
| `prompts.succession_summary` | What the models that write a [compacted](#succession-compaction) conversation's summaries and account are asked, and how the agent is given them, chosen when a session first needs one | `default`, and `single-summary` once the location has an entry of its own |
| `prompts.model_check` | What a model is told in the requests that [find out what it does](interfaces-and-tooling.md#checks-of-a-model), chosen for each check | `authored` |
| `prompts.delivered_material_frame` | The frame around material another conversation wrote, such as a delegated agent's result | `authored` |
| `turn.closing_account_request` | The request for a final account when the model's last round after tool rounds returns none | `authored` |
| `turn.reasoning_replay_default` | How far earlier reasoning is sent back to a model with no [Earlier reasoning](interfaces-and-tooling.md#earlier-reasoning) setting of its own | `provider_default` |
| `turn.short_replies_default` | Whether a model with no [Short replies](interfaces-and-tooling.md#short-replies) setting of its own is asked for short replies | `model_default` |
| `turn.recent_result_images` | How many of the newest [images in tool results](interfaces-and-tooling.md#images-in-tool-results) a model that reads images is sent as images, where `[tools] recent_result_images` is unset | `authored`, which sends three |
| `browser.snapshot_priority` | What a browser snapshot too large for its limit keeps | `page-outline`, and `interactive` once the location has an entry of its own |

A location with one variant always serves it, and forcing any other name is
refused.

Plugin packages add locations by their `variant_of` declarations:
`slot.<slot>` (for a step added beside a slot, `slot.<step id>`),
`tools.<name>`, `providers.<name>`, `reply_controls.<name>`,
`web_actions.<name>`, `hooks.<point>.<function>` and
`provider_wrappers.<name>`. Their variants are the names of the plugins that
share the function and, for a slot, the filler the turn graph names, which is
its default. A web action also has the default `built_in`, which serves when
the location is absent. The same `enabled` and `forced_variant` keys apply. A
turn-graph branch that shadows succession adds `turn_graph.<branch id>`, with
variants `live` (the default) and `shadow`.

### Alternatives

What can be forced or drawn at a location depends on the alternatives
registered there. Those of `context.assembly` are JavaScript files the
operator writes, a plugin location's are the plugins that share it, and every
other's are given above.

A context assembly alternative is a `<name>.js` file placed in an
`assemblies/` directory under the config hierarchy (global, topic, or agent —
the most specific wins). `<name>` takes lower-case letters, digits and
hyphens; a file named otherwise is never found. List it in `[context]
alternatives` so the selection loop includes it:

```toml
[context]
assembly = "default"
alternatives = ["my-variant"]
```

The script runs in a caged V8 isolate (no IO, no network, no timers, no clock)
with four globals:

- `elements` — the turn's context elements, read-only:
  `[{ name, priority, source, tokenCount, messages }]` where `messages` is
  `[{ role, text }]`. A template-backed element such as a briefing also
  exposes `render()`. It returns a copy with `{{name}}` placeholders
  replaced by current session values and missing values rendered as
  `⟦unset:name⟧`. Pass `briefing.render()` to `add()` for substitution.
  Passing the original element adds its literal message text.
- `ctx` — read-only assembly context. `ctx.variable(name)` returns the
  current session value or `undefined`.
- `add(element_or_messages)` — appends an element (pass an entry from
  `elements`) or a raw `[{ role, text }]` array to the output, in call
  order. A message taken from `elements` — in its element or on its own —
  reaches the context whole, with any tool calls, tool results and images it
  carries beyond the role and text the script sees. A message the script
  writes is text in the `system`, `user` or `assistant` role; one in the
  `tool` role fails the assembly, and the default assembly serves the turn.
  A composition that holds only part of a tool round — a result without
  the call it answers, or a call without its result — fails the same way,
  since providers refuse such a request: pass on a tool round whole.
- `omit(name, reason)` — declares that the composition deliberately leaves
  the named element out. Any baseline element neither added nor declared
  through `omit` is restored with a warning.

Element names for `add()` and `omit()`: `orientation`, `working_norms`,
`memory`, `materials` (with active reference material), `prompts`, `skills`,
`history`, each briefing's `elements/<name>.md` name, and `succession` in a
turn that goes on from a [diagnosis](#wall-triggered-succession). A baseline
element neither added nor omitted is restored with a warning.

A minimal reordering assembly (`assemblies/my-variant.js`):

```js
const byName = Object.fromEntries(elements.map(e => [e.name, e]));
add(byName.orientation);
add(byName.prompts);
add(byName.history);
```

Each assembly has separate 32 MiB ceilings for its heap and its
fixed-length buffer backing stores. Resizable buffers are unavailable.
`Math.random()` and host-locale methods such as `localeCompare()` and
`toLocaleString()` throw `NondeterministicCallError`, even when the script
supplies an explicit locale.

When a script errors or reaches a limit, the built-in default assembly
runs and the context report records the reason. A script that runs without error but
leaves out baseline elements has them restored by the baseline floor, with
warnings — except elements the script declares as omitted via `omit()`,
which stay out. If the final composition ends up genuinely empty (every
baseline element was declared omitted and the script added nothing else),
the assembly also falls back to the default.

When a location is selected:

- The `turn.` locations are selected at the session's first turn, and later
  turns reuse the record. A delegated session selects none of them and serves
  their defaults. `turn.recent_result_images` is the exception: it is selected
  at the first turn that runs on a model that reads images while `[tools]
  recent_result_images` is unset, which may be a later turn or none. A model's
  own `reasoning_replay` or `short_replies`, and a count set in `[tools]
  recent_result_images`, override what is selected.
- `browser.snapshot_priority` is selected when a snapshot with accessibility
  page content first exceeds `max_snapshot_bytes`; a flat DOM fallback selects
  none. `page-outline` elides subtrees holding a heading or navigation last;
  `interactive` has no outline preference. `interactive` can be drawn or
  forced only while `experimentation.locations` has a
  `"browser.snapshot_priority"` key. An invalid pin fails the snapshot call
  with "the browser snapshot settings are invalid".
- `context.opening` offers `built-each-turn` on the same condition
  (`experimentation::only_once_configured`): it rewrites the opening on
  every change, so a provider re-reads the whole conversation.

### Where selections are shown

**Activity → Record → Variants chosen** lists recorded selections with the
location, variant, reason, session and turn that made the selection. Later
turns add no further event. A missing event for a particular turn does not
identify a recording failure.

### Configuration cascade

Experimentation settings cascade through the file hierarchy (Global → Topic
→ Agent). Per-location entries merge by location id across layers: a topic
file can force a variant the global file leaves to chance, and an agent file
can disable a location the topic file enables.

## What a conversation opens with

By default a conversation starts with common tools and a short list of
other tools and skills. The agent can search by name or purpose
(`tool_search`), read the arguments for a tool or just one of its operations
(`tool_help`) and call a tool by name (`tool_call`). Search covers even the
names that did not fit. Loading a skill still takes `skill_activate`.
Permissions, approval and the record of a call follow the tool that runs.
When a session gets all its tools in full, a long list of skills still
starts with just the names and descriptions that fit. An agent that can
load skills can find the rest with search even without tool help. Without
search it can read the list a page at a time through `skill_activate`.

To compare with sending every definition, start a new conversation after
setting this in `config.toml`.

```toml
[experimentation.locations."context.tool_offer"]
enabled = true
forced_variant = "in-full"
```

A request opens with the tool definitions, then the system messages the
elements render. A turn sends the opening its thread already stands on, so a
provider's prompt cache serves the whole conversation; `turn::opening`
settles it for ordinary and delegated turns alike.

- Each element gives its text as keyed parts (`ContextElement::opening_text`).
  `turn_openings` records the elements of a turn that opens afresh, as sent,
  with the digest of each tool definition and the provider and model;
  `sent_tool_definitions` holds the definitions by digest.
- A later turn sends the recorded elements and compares what they would say
  now with what the model has been told, part by part
  (`swage_context::opening::changes`). What differs is told once, as a text
  part on the turn's first user message ahead of its time. A part with new
  text stands between tags that name it and, where the first line of the
  earlier text does not hold that name, quote how it began; parts that no
  longer apply, and tools withdrawn or given back, are listed by name
  (`opening::change_note`). The note is recorded in `turn_openings.told_text`
  and replayed with that message. The beginning quoted is the text's first
  line, and as many more as set it apart from every other text the model has
  been told.
- What the person has taken away is not told, since the kept opening would go
  on sending it. Each `turn_openings` row lists in `lent_json` the trusted
  folders (by path) and the reference material (by id) the turn's instructions
  drew on (`turn::opening::lent`), and a turn that no longer has one of them
  opens afresh. So does one whose opening, notes or new note hold a stored
  secret's value: `SentOpening::held_a_secret` says so of an opening whose
  record is masked. Such a turn also clears the thread's kept
  program conversation, so a program that holds the conversation itself is
  handed it anew. So does any other turn that opens afresh, but for one that
  does so for `model`, `tools` or `assembly`, or for a note a token budget cut:
  there the same provider's program goes on. `SentOpening::still_held` keeps
  the notes and texts sent before, which it still holds, to be checked for
  secrets as the rest is. A note in its own conversation outlasts the opening
  it was told under, so `SentOpening::told_before` keeps which parts it was
  told of, and the turn tells it those that say something else by now. It does
  not go on where the assembly now leaves such a part out.
- A withdrawn tool keeps its definition in the request, is told as withdrawn,
  and is refused by the dispatcher as any tool not offered is.
- A tool the run takes by calling it is listed after those the opening sent, for
  the rest of that turn (`ToolDispatcher::tool_definitions`).
- A turn opens afresh, for the reason in the report's `opening.opened_for`:
  `first`, the thread had no opening; `model`, another provider or model
  answers; `tools`, a tool was added or its definition altered; `compaction`,
  a summary took the place of earlier messages, or the assembled request no
  longer carries a note or a `skill_activate` result the opening rests on, as
  when a token budget cuts the history; `assembly`, the context program leaves
  out other elements than the opening's did, or a program that may leave
  elements out meets one the opening did not have; `taken_away` and `secret`,
  as above; `unrecoverable`, the stored secrets could not be read to check the
  opening, or there was a change to tell and no message to tell it on. An
  opening that cannot be read back is reported as `first`.
- Where no program goes on, a turn that opens afresh tells of one thing: each
  skill a `skill_activate` call in the history loaded that the session no
  longer has. The call's result is still in the conversation, and the note that
  withdrew the skill is not.
- An element the program left out of the opening (`SentOpening::left_out`) is
  handed to it as it stands on each turn, and no change to it is told.
- An element that returns no `opening_text` is built for each turn: memory,
  the history, a succession summary, and an element a step wrote. The text a
  context program or an authored assembly makes of the elements is its own.
- `skill_activate` results since the opening's turn replay whole. While the
  instructions are in what the model is sent
  (`TurnSkillFiles::set_carried`), or once a call of the model's own has been
  answered with them (`ToolExecutionStrategy::model_answered`), a further call
  returns `name`, `directory` and `status`, without `instructions`. That ends
  for instructions a compacted conversation no longer holds
  (`ToolExecutionStrategy::conversation_compacted`).
- The agent's own compaction runs after the opening is settled and leaves it as
  it was sent. Before the first tier, `StandingChanges::restate` takes every note
  out of the conversation and tells all that differs from the opening, loaded
  skills included, in one note on the message every tier keeps. The thread's
  records are unchanged, so the next turn replays the notes where they were told.

## Succession compaction

Before each request, including after tools run, Swage checks how much
room the conversation, tools and other instructions need. It uses the
model's context window, taking your override first, then the provider's
listing, then 32,768 tokens if neither gives a size. It allows a fifth
for the reply, or the reply limit if smaller. The automatic threshold is
80% of the remaining space. Settings shows the calculation and lets you
choose a message or token count instead. Swage stops if the request
still exceeds a known window after compaction. If the window is unknown,
Swage uses the estimate to decide when to compact and lets the provider
decide whether the remaining request fits.

When the request passes the threshold, Swage saves a summary of the
work since the last cut. If what has to stay already fills the token
threshold, Swage waits for a summary’s worth of work to accumulate,
unless the request needs shortening now. A cut made ahead of need is left
out where nothing shorter came of it last time, until there is twice as
much to work with, and where the summary could fill the window.

The first summary usually follows the standing instructions. Once there
are several, Swage draws one account from them, which stands in place of
the summaries it covers. A summary of work done on your current request
goes just after that request, and the latest one always stands there by
itself. In the middle of a long request the agent can therefore have two
summaries and no account yet. This helps it avoid doing the same work
twice. A summary holds the details of its own stretch and is never rewritten. The account is short:
where the work stands now, and the person's rules and decisions with
their reasons. The agent is told which of the two it has been given, and
an agent with the `conversation` tool is told to look up what it leaves
out. The current request and corrections stay in full. Swage keeps the
latest tool calls and results together, summarising that exchange too
if the request would otherwise be too long.

An exchange too short to summarise can be given to the agent in its own
words, under the name of whoever wrote each message. One with a picture
stays where it is, picture and all, and Swage makes room from what came
after it. Only if that isn't enough does the agent get its words without
the picture for that turn. Changes to the
[opening](#what-a-conversation-opens-with) are restated on the current
request when earlier messages go. An installed program that keeps its
own conversation manages its own space.

Expand a compaction in the conversation to read the summary and any
account written then. The original messages stay available, and an
agent with the `conversation` tool can search and read them. A branch
inherits only what was written by the point where it starts. If an
account update fails, the last account and newer summaries stand in
until the update succeeds, provided they fit. A refusal for length
allows one shorter attempt. Only the model's own refusal counts: a
[plugin](interfaces-and-tooling.md) that stops a call is not asked again
with a shorter one. If the request can't be made shorter or
the second attempt is refused, the turn stops.

An assembly that leaves the history out is sent no account of it. What
Swage summarises during such a turn, and any note a plugin supplied for one
turn alone, serves that turn and isn't saved (`Conversation`,
`swage-agent/src/compaction.rs`).

What the writers are asked and what the agent is told is one
`CompactionWording` (`swage-context/src/succession/compacting.rs`), which a
session draws at `prompts.succession_summary`. Each compaction record names
the one it used in `wording`: `summary-and-account`, which `default` serves,
or `single-summary`, the one instruction and frame used for both before.

- A summary's writer is given the standing instructions, then the stretch,
  with a message that stays before the agent shown where it was said. Under
  `summary-and-account` an account's writer is given every summary of the
  conversation by number, with the previous account while all of it fits in
  one request. Under `single-summary` both are asked for alike, from the
  messages or summaries as one run of text, with no numbers and no previous
  account.
- Material too long for the writer's window is written up in parts, and the
  parts are joined. Later parts repeat the request the work was for, whole
  wherever it leaves room for some of the work and by its two ends
  otherwise. Under `summary-and-account` a message that goes on into the
  next part keeps its speaker's label, a point keeps the label it stood
  under, and an account's parts carry the numbers they came from.
- The default instructions ask for labelled points. At least one label
  must have a point, even in a partial summary. A reply without one
  stays in the record of the call and cannot replace the conversation.
- The writer thinks as little as its model allows. Where thinking can't be
  turned off, the request leaves room for it beside the text
  (`compaction/writing.rs`).
- A model call is on the compaction's record once its request has left,
  with its answer or without one. That holds for a plugin's calls, for those
  a diagnosis is written from, for a turn stopped while one was waiting, and
  for a request that failed and was sent again or to another provider: each
  is listed by itself (`complete_recorded`). Where nothing was written, the
  turn names no summariser as having served it. `actual_strategy` is then
  `saved-summaries` where the conversation went on from summaries it had, and
  `own-words` where messages were only given in less room. An exchange that
  no summary could shorten is a `failure_reason` only where the whole request
  came out no shorter.
- After a refusal for length the known window is in doubt. A picture, or a
  question whose work is summarised, then stays only where the request and
  its reply take no more than the conversation's own model was sent and
  answered while the summary was written (`is_known_to_fit`). All the room
  asked for the reply counts, whether the request or its adapter names it,
  and not the fifth of a window that planning sets aside at most. What was
  answered is read from the request as it left, since a step can shorten it,
  and only from a call marked `to_conversation_model`. The mark goes by the
  catalogue entry and the exact model id, as another provider can serve a
  model of the same name. A custom step's calls have it where they go through
  `complete_conversation_summary` or a plugin's model grant.
- A saved stretch names the message or call it came after (`follows`), so
  that it keeps its place when its own rounds are not read back.
- The thread is named to the agent only where it has the `conversation` tool
  and something it was given is stored.

A separate context `budget` can limit what the default assembly takes
from history in the first place. It drops whole old rounds, keeping
system messages and the latest exchange even if they alone exceed the
budget. A script's assembly gets a warning in the report if over budget.

### Wall-triggered succession

A wall is a repeated failure. Where a session meets one, whatever the
context's size, a diagnosis of the older history written by models replaces
it. With `context.diagnose_failures = false` only the usual compaction
threshold applies. Otherwise Swage counts failures since the last
successful tool call across the six most recent turns in
`TurnState::Completed`, `Incomplete`, `Failed` or `Interrupted` state:

- 3 failures of the identical tool call (same tool, same arguments), or
- at least 5 failed tool calls and failed turns combined.

The first trigger is checked first; when both are present, the repeated-call
signal is reported.

The older history is sent to models once, to the readers: each is given its
part in `conversation_part`, with the agent's focus in `requested_focus`, and
reports in two tagged sections, `part_notes` (the user's rules, then what the
part established) and `part_failures` (`READER_INSTRUCTIONS`). The synthesis
(`recorded_failures` and every report in its own `part_report` tag, in
history order) and the notes (the standing context and the same reports,
under `SUMMARY_FROM_PART_REPORTS_INSTRUCTIONS`) are then written side by
side, never from the messages. A reply has no output limit of its own; a reader's report
cut at the provider's limit fails the pass. The successor replaces the older
history with the notes followed by the synthesis (`turn/succession.rs`),
under a heading of their own (`SuccessionElement`), since the runtime may put
a summary or account at the head of the same request.

- **Reuse:** a turn whose recent walls match the set its predecessor's
  diagnosis answered carries that diagnosis and its notes again over the same
  split, with no model call. A recorded diagnosis without notes is written
  afresh.
- **Restoration:** once the checks find no wall, the turn goes on from the
  conversation's saved summary or account and what came after it, or from its
  full history where it has not been compacted.

The diagnosis readers and the synthesis are selected by model catalogue entry
or alias, resolved as ordinary turns resolve a model. When unset, the session's
own model is used.

If any reader fails or returns an empty, withheld or cut report, or the
synthesis or the notes cannot be written, the turn falls back to threshold-only compaction and compacts only when its context
exceeds the threshold.

Transient provider failures — rate limits, timeouts, HTTP 5xx responses,
malformed streams, and connection errors — do not trigger wall succession.
A provider refusal sets the turn state to `Refused` and leaves the window
unchanged.

The compaction record carries `requested_strategy` `succession-degradation`,
and `actual_strategy` `succession`, or `none` where the pass failed. It
includes a diagnosis record with the walls answered, the synthesis and the
notes, and each model call's stage, model, usage, report, duration, and any
failure reason, with the pass's own `duration_ms`: the time the turn spent
preparing before its first request. The three readers share the older history
by size, each slice near a third of its tokens and never parting a tool call
from its result (`reader_slices`). A reused diagnosis names the turn it was
originally written for. The assembly report retains compaction decisions from
the first assembly and the successor in pass order, even when their names
match.
