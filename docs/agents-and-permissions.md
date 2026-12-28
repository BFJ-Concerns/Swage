---
description: How Swage defines agents (including conversational authoring and the API), reads operator guidance from AGENTS.md, resolves tool permissions, enforces approval, isolates tool execution, handles delegated grant inheritance, resolves effort per model, configures context assembly and compaction, controls experimentation and variant selection, carries on a session whose calls keep failing, and configures voice transcription and synthesis
---

# Agents and permissions

What an agent is, what it may do, and what it asks you first. Use this page to
create and configure agents, set their permissions, and understand the sandbox
their commands run in.

- **Setting up agents:** [definitions](#agent-definitions), [changing the
  configuration from a conversation](#configuration-in-conversation),
  [reasoning effort](#effort), [standing instructions in
  `AGENTS.md`](#operator-guidance-agentsmd), [web
  search](#search-configuration).
- **Deciding what they may do:** [permission presets](#permission-presets),
  [tool permissions](#tool-permission-model), [tools a wildcard leaves
  out](#tools-a-wildcard-leaves-out), [limits on delegated
  work](#dispatch-bound-grant-intersection).
- **Confining commands and answering questions:** [the
  sandbox](#sandbox-isolation), [a machine that cannot
  sandbox](#a-machine-that-cannot-sandbox), [approvals](#approval-flow).
- **Tuning context and voice:** [context](#context-configuration), [summaries
  of long sessions](#succession-compaction), [voice](#voice-configuration).
- **Comparing alternatives:** [experimentation](#experimentation-controls).

## Agent definitions

An agent definition is a reusable configuration that gives a session its
character — its instructions, model preference, tool permissions,
skills, and optional output schema. Each definition carries a stable `id`
that sessions reference.

Definitions can be **global** or limited to a topic or the general scope.
Within a scope, a definition with the same id takes precedence over the
global definition.

New chats start with **Assistant**. Under **Settings → Agents**, choose the starting agent for the installation. A topic’s **Agents** tab can override that choice or inherit it again. The new-chat picker lets you choose any selectable agent for one conversation. If the configured agent becomes unavailable, Swage starts new chats with Assistant and shows the unavailable choice in Settings.

### How the overlay works

At each turn, the gateway overlays the session's topic and agent layers
(their `config.toml` files and `instructions/` directories, Global → Topic →
Agent) on the running configuration — the global layer as loaded at startup
and replaced by Settings saves — then overlays the agent definition on top.
Each layer's files sit in a directory under the data root (`~/.swage`, or
`SWAGE_HOME` when set):

| Layer | Directory |
|---|---|
| Global | the data root itself |
| General | `general/` |
| Other topics | `topics/<slug>/`, where `slug` is the topic's short name, listed by `GET /api/topics` |
| Agent in a topic | `topics/<slug>/agents/<agent_id>/` |
| Agent in General | `general/agents/<agent_id>/` |

`agent_id` is the id of the agent the session runs as. Wherever this page
says to edit a topic's or an agent's `config.toml`, it is the one in that
directory.

The overlay:

- **Instructions** are appended after the configuration's own instructions
  (the merged `instructions/` content), extending them.
- **Tool permissions** can only narrow the config's grants. A wildcard
  allow list defers to the other list, except for the
  [tools a wildcard leaves out](#tools-a-wildcard-leaves-out), which both
  lists have to name. Otherwise Swage expands each list's
  bundles into the tools they hold and keeps the tools both lists then
  name. For example, `browsing` on one list and `browser_navigate` on the
  other keep `browser_navigate`, since the `browsing` bundle holds it.
  Denies from either side stand.
- **Skills** are set directly from the definition. **Output schema** and
  **output retry limit** replace the configuration's only when the
  definition sets them; left empty, the configuration's stand.

A malformed permission overlay is logged and ignored — the config's own
grants stand rather than the session silently running with an unintended
permission set.

### Creating and editing definitions

Definitions can be created and edited through two surfaces.

**In conversation.** Ask an agent to create a named agent you can choose for
future sessions. For example:

> Create a global agent called Reader, id reader, that searches and reads
> files without changing them. Give it standing instructions to avoid
> modifications and allow only file_read, file_list and file_search.

To edit it, ask: “Change Reader's instructions to cite file paths in answers,
keeping its other settings.” The agent can list definitions to find the id
behind a display name. Creating refuses an id that already exists at that
scope; editing changes only the fields supplied and refuses a missing
definition. Supplied instructions replace the whole text, so a revision
must retain any instructions you want to keep. Optional fields can be
cleared; the name, description and instructions cannot be cleared with
`null`.

The agent needs the `agent_definition` tool. Its shipped bundle,
`definition-authoring`, also includes `task_definition` for delegated work
contracts. In **Settings → Tools**, add `definition-authoring` to
**Tool allow rules** if you use restricted rules; the default `*` already
allows it. If you have overridden the shipped bundle mapping, the
`definition-authoring` bundle under **Tool bundles** must hold
`agent_definition` and `task_definition`.
Denies and narrower agent or delegation grants still apply. An agent that
lacks this tool cannot grant itself access.

Definitions are global by default. Ask for a topic-specific definition to
limit it to the conversation's topic; the tool cannot target another topic. In
a conversation without a topic, this option limits it to the general scope. A
topic-specific definition hides a global definition with the same id there.
Say which scope you mean when editing or deleting one. Deleting is permanent,
though the definition can be recreated. The
[schedules](interfaces-and-tooling.md#schedules) that run as a deleted agent
stop running until it is restored where it was; the agent that deletes it
tells you which.

Tool permissions can only narrow what the configuration grants. The shipped
**Assistant** and **Memory curator** cannot be changed or deleted through
this tool. Invalid ids, blank display names, empty or duplicate skill names,
malformed permission overlays and invalid output schemas are refused.
Ids use lowercase ASCII letters, digits and hyphens. Saving a model preference
outside the configured catalogue is refused with the available ids; choose
the model when starting a session.
At run time, a turn whose agent's definition chooses a model the catalogue
no longer offers is refused, naming the agent and the model, rather than run
on the default model, unless the conversation or the request chooses a
model of its own, or the task the turn runs names one. A task's model that
is no longer offered is refused the same way, naming the task.
Approval requirements belong in configuration files, not in a definition.

Open **Settings → Agents** to read the definition's instructions, model
preference, tool permissions, skills and output contract, and any [tools it
names but does not get](#tools-a-definition-names-but-does-not-get). Its name
is also available under **Agent** in the new-session picker for the scope
where it is visible. Creating a definition does not switch the conversation
you are in to that agent. If the page was already open when an agent made the
change, leave it and open it again to see it.

Every creation, edit and deletion records the whole definition before and
afterwards. In **Activity**, choose **Record** and then **Setting changes**.
Expand **Full state before and after** to see both.

**Through the API.** `POST /api/operator/agent-definitions` and `PUT
/api/operator/agent-definitions/{agent_id}` both save a whole definition, and
a field you leave out is cleared. `POST` creates an agent: where that scope
already has one with that id, it answers 409 and leaves that agent as it was.
`PUT` replaces the agent, or creates it where there is none. `DELETE
/api/operator/agent-definitions/{agent_id}`, with `topic_id` in the query for
a topic's own, deletes one. A complete request to `POST`:

```json
{
  "id": "reader",
  "display_name": "Read-only assistant",
  "description": "An agent that can search and read but not write.",
  "instructions": "You help the user find and read information. Do not modify files.",
  "tool_permissions": {
    "allow": ["knowledge_search", "knowledge_orient", "docs_read", "file_read", "file_list", "file_search", "url_fetch", "web_search"],
    "deny": [],
    "bundles": {}
  }
}
```

`description` is required. `topic_id` scopes the definition to one topic; omit
it for a global definition. The `tool_permissions` object carries `allow`,
`deny`, and `bundles`. `bundles` says which tools a bundle name in either
`allow` or `deny` stands for. `deny` can also name a bundle in **Settings →
Tools**, and withholds all its tools. If the definition has a bundle of the
same name, its own is the one withheld. `allow` reads no bundles from
**Settings → Tools**, so with `"bundles": {}` name each tool you allow. An
explicit `require_approval`
field is refused before saving, including an empty list. Set approval
requirements in the config files. Optional fields not shown above are
`model_id`, `skills`, `output_schema`, `output_max_retries` and `light_work`.
Set `light_work` to `true` for an agent whose delegated work needs no strong
model: work another agent hands it then runs on the [Light work
model](interfaces-and-tooling.md#the-light-work-model), where one is chosen
and neither the definition nor the task names a model. A conversation you open
on the agent is not affected.

## Configuration in conversation

The shipped `configuration` bundle groups the tools in this table. They can
also be granted one by one in **Settings → Tools**. Whatever an agent changes
with one of them is checked and applied as the same change made on the
Settings page is, and recorded (see [What is recorded](#what-is-recorded)).

The default `*` does not grant `security_settings`, `settings`, `channel` or
`turn_graph`. To give an agent one of them, read [Tools a wildcard leaves
out](#tools-a-wildcard-leaves-out).

| Tool | What it reads or changes |
|---|---|
| `agent_definition` | The agents available to this conversation, including their definitions. It can change authored definitions in the global scope or the conversation's topic, and choose the agent new conversations there start as. |
| `model_provider` | The configured providers, their model catalogue, the default model and the Light work model. It can select the default model, choose or clear the Light work model, set or clear a model's default reasoning effort, control how far earlier reasoning is sent back on providers that support it, set or clear whether a model takes supplied reasoning and whether its provider drops earlier reasoning, set or clear whether a change of effort loses the provider's prompt cache, and set or clear whether a model reads images, whether it takes tools, whether it can make several tool calls in one reply, and which reasoning control it has. For each value in force it says where it comes from: the model's own setting, the provider's settings, the provider's model listing, what Swage found by asking the model, or the protocol's default. It says so where asking the model settled nothing. It refuses replay changes for Codex, Antigravity, Claude subscription and plugin providers, and a new or changed default effort that no request to the model would carry. |
| `topic` | The topics, as the sidebar and a topic's settings page show them. It can create, rename, describe, tag and delete a topic, attach a folder to it, detach one, trust or stop trusting one and relink one that has moved, list the folders on the gateway's machine to find one to attach, choose the saved surfaces each new session in the topic opens with, and choose the agent each new conversation in the topic, or in the whole installation, starts as, from the agents it lists for that topic or for the installation. A topic's security checks are read and changed with `security_settings`, not here. An agent cannot delete the topic its own conversation is in. Nobody can delete a topic that holds orientation cards, citations or curation assertions: Swage says which it holds, and what is running there goes on. |
| `security_settings` | The installation or topic security settings, including the preset for new sessions. It can change those settings and clear overrides so they inherit again. It reads the permission preset of the session it runs in and cannot change it. The gateway token check is installation-wide. |
| `settings` | The installation's settings as the Settings pages show them: providers and their models, the default model, generation presets, the speech models, the settings for tools, memory, context and sessions, such as web search, the shell's time limit and when a session is archived, the plugins that stand around every provider call, and how your browsers draw Swage under Appearance and Accessibility. It can change any of them by naming only what it changes, add or remove a provider or a preset, ask a model a few small questions to find out what it can do, and restart the gateway where Settings offers to. [What `settings` leaves to you](#what-settings-leaves-to-you) gives its limits. A wildcard grant excludes it, because it can change which tools agents are allowed and which model judges a request. |
| `skill` | The skills agents can load, each with whether it is switched on. It can switch a skill on or off for every topic. |
| `channel` | The messaging services an agent can be reached through, the chats already linked, and which link codes are not yet used and where each leads, without the codes themselves. It can issue a link code for Telegram, which sends the linked chat's replies back to that chat and nowhere else. A wildcard grant excludes it, because a code lets a messaging account talk to an agent as you do. |
| `turn_graph` | The turn graph and its revisions, as Settings → Turn graph shows them. It can propose a revision and put an earlier one back into service; either is refused where the graph has changed since the agent read it. A wildcard grant excludes it, because a revision can remove a plugin's veto or replace the step that judges a request a session's grants do not cover. |

Some of these changes widen what later work can reach, so a session that
reviews actions asks you before each, even in a sandboxed turn: attaching,
trusting or relinking a folder, choosing the starting agent, listing the
machine's folders, and changing which plugins stand around provider calls,
whose code runs outside the sandbox. It does not ask where an answer you had
remembered already covers the call, nor in a turn nobody attends: a helper's,
a schedule's, or one started from a linked chat.

### What `settings` leaves to you

An agent with `settings` reads an address, such as a provider's or the search
backend's, by its origin alone, and a provider's key only as whether it has
one. It cannot:

- attach a key the installation already holds, in an environment variable or a
  stored secret, to a provider. It can give a provider a key you give it. You
  choose a stored secret on the Providers page, and name an environment
  variable in `config.toml`;
- change where or how a provider that holds a key sends it: its address, its
  protocol, or whether the key may travel unencrypted;
- sign a provider in or out, such as Codex, or choose whether Claude Code may
  run turns on whatever it is set up with;
- choose or clear a program the gateway runs on its own machine, such as the
  Python interpreter or the browser, or change the hosts the browser may reach
  beyond its defaults. You set these in `config.toml`;
- point a provider or web search at a private, link-local or metadata address,
  such as those a home or office network uses, or at any address this machine
  holds. The exception is an address whose scheme (`http` or `https`), host
  and port are those of one you have already given a provider or web search, so
  an agent that changes only the path of a service of yours leaves it in reach.
  Another machine on your network that holds a public address is reached as any
  public address is.

Swage keeps to the last of these on every later call, even if the address
comes to lead somewhere else. No plugin that builds the requests to an address
an agent set, or stands around them, is handed a secret you granted it.
Settings marks such an address until you choose **Trust this address**.

A change that names something that is not a setting is refused, so a misspelt
name is never reported as saved. Choosing a default model makes its provider
the default too.

### Tools outside the bundle

`conversation` lists and reads conversations, starts an empty one in a topic
or in the general scope, branches one from a message, sets a branch aside,
stops a running conversation as Stop does, deletes one, switches one to
another model or another effort, and attaches reference material to one or
removes it. It changes no conversation's agent or permissions, and sends no
message. An agent cannot stop or delete the conversation it is running in.
It can also search every conversation, archived ones and branches included, by
what was said in it or what a tool returned, and open one at the message
found.

Three tools let an agent act in your place in another conversation or in a
workflow run, where what it does runs with that conversation's or run's agent
and tools rather than its own. No shipped bundle holds any of them and a
wildcard never grants them: see [Tools a wildcard leaves
out](#tools-a-wildcard-leaves-out). Each change is asked about first in the
turns that [the changes above](#configuration-in-conversation) are.

- `conversation_turn` sends a message to another conversation. With
  `conversation`'s branching it does there what **Edit message**, **Ask
  again** and **Try again** do in the web UI. It also runs a control a plugin
  offers on a reply. The turn it starts counts as unattended: nobody is asked
  about its calls, and a folder or site beyond the conversation's grants is
  refused unless something already allows it. It runs under the conversation's
  permission preset or the agent's, whichever allows less.
- `pending_question` lists the questions conversations are waiting on you to
  answer, as Activity shows them, and answers one, with any scope the question
  offers. An answer it remembers never applies to the agent's own work, so the
  agent's own later questions are still put to you; the remembered answers in
  Settings say whose work each such answer leaves out. It cannot allow a
  conversation's switch to unrestricted, or answer for you a request to use a
  browser page yourself: those wait for you.
- `workflow_question` answers a question a workflow run is waiting on, in any
  topic: a [decision hold](workflow-engine.md#decision-holds), with one of its
  verdicts, or an event the script is waiting for. An agent refused because
  the work it is doing came from that run can answer once that turn is over.
  The agent reads what the run asks with `workflow`, so grant it both.

None changes anything in the agent's own work: the conversation it is
running in, one that started it, one it started, one started by the same
work, or a workflow run any of those started. The agent can still read the turns,
controls and waiting questions there. A conversation the agent opened with
`conversation` is its own work too, so it cannot answer that conversation's
questions or its workflow runs, though it can send messages there. A run
also counts as the agent's own when a reply control the agent ran in
another conversation started it, or when it began in a turn that the
agent's message or reply control started there, or that a schedule the
agent made, changed, resumed or ran started there. This is
recorded as the run starts, so deleting the conversation or schedule on
the way does not change it. Where the record is missing, no agent can
answer. Everything they do is recorded as the agent's, not yours, in the
record of the conversation acted in. The record of an answer to a workflow
run, or of an answer remembered for a topic or everywhere, is kept even when
the conversation it came from is deleted.

`surface` lists and reads any conversation's surfaces and the surface library,
and makes the changes the surface panel and the library make: create and
rename a surface, write, move and remove its modules, leave, edit, resolve and
delete notes, put a removed module or note back, save a surface to the
library, change a library entry's name, description or tags, and delete a
library entry. A note it leaves or edits is recorded as that agent's.

`workflow` lists a topic's saved workflows and reads one with its script, so
that an agent asked to change a workflow can start from what is saved; it
saves changes with `workflow_save`. It also lists and reads workflow runs as
Activity shows them, stops a run, and resumes an interrupted one. A Stop an
agent asks for is recorded as that agent's, in its conversation.

A graph proposed with `turn_graph` that passes its checks serves at once,
for every session; one that fails is recorded with the reason, and the
revision before it goes on serving. No revision is edited or removed. See [The turn graph](interfaces-and-tooling.md#the-turn-graph).

`plugin_settings` lists, reads and saves the settings sections installed
plugins declare. For a section that varies by model, it can read or change the
defaults or one model's override. A read-only session with this grant can list
and read sections. Saving requires a session that allows changes. See [Reply
controls and settings
sections](interfaces-and-tooling.md#reply-controls-and-settings-sections).

`plugin_package` lists the installed plugins, installs a package from a path
on the gateway host, enables or disables a plugin, by default where the
conversation is, and removes one. It also grants a plugin a secret the plugin
asks for, or takes the grant away. It grants only a secret an agent stored
with `secret`, whose value the agent gave or had generated; a secret you
stored, one you have since given a value of your own, or one read from the
gateway's environment or a file, is yours to grant on the Plugins page,
because a plugin's code reads what it is granted and an agent can install the
plugin it grants to. A plugin runs code outside the sandbox in every turn
where it is enabled, so you are asked before each install, enablement or
secret grant in the turns that [the changes
above](#configuration-in-conversation) are asked about in. The question for an
install or enablement says how the plugin runs, its grants, tools, hooks,
placements and secrets. It names the browser controls the plugin can replace
and the setting for each in the requested scope. For the conversation’s topic
it also shows any different choice configured for the conversation’s agent. A
disablement, a removal or taking a grant away is reviewed like any other
action. See [Installing from a
conversation](interfaces-and-tooling.md#installing-from-a-conversation).

`secret` lists the secrets the gateway keeps, never with their values, and
stores, changes, rotates, revokes, restores, removes and checks them. It
removes only a secret an agent stored. Once a login is stored, which agents may
use it, whether it waits for your yes and how long it is kept are yours to
change, under Settings → Logins. The secrets an agent
stores are managed ones whose value it gives or has generated, owned by
`agent`, an owner Swage gives to no secret anyone else stores. No answer gives
the agent a value, one it had generated included, and nobody is shown a value
an agent had generated, so it is used only through the secret: by a plugin
granted it, by a tool given its `secret://` reference, or by a program that
[fetches it by name](interfaces-and-tooling.md#logins-in-programs). Registering
a secret read from the gateway's environment, a file on its host or a command,
or changing where one is read from, stays yours. It can rotate a managed secret
you stored by giving its new value, so it can put a new key you give it in
place. A secret an agent stored becomes yours once you give it a new value, and
any plugin an agent had granted it to loses the grant. A wildcard grant
excludes this tool, because a rotated or restored secret changes whose account
a service is used on.

`remembered_answer` lists the answers the installation remembers, as Settings
→ Security shows them, and forgets one, so that what it allowed is asked about
again, unless a wider answer still allows it. A forgotten answer is recorded as forgotten by you or by the agent, in
the conversation it worked in.

`recovery_export` captures a [recovery
export](interfaces-and-tooling.md#recovery-exports) and lists those captured, as
Settings → Recovery does, each by what it counts. An export carries the value of
every secret Swage stores itself, so no agent reads one: you download it from
Settings → Recovery. A login that a command reads, one in your own password
store included, is in it without its value.

None of these tools changes the permission preset of a conversation, the
agent's own or any other. You switch it from the **Permissions** menu in
the conversation. An agent granted `security_settings` can read the preset it
runs under, and one asked to change it tells you where to.

### What is recorded

Most changes made with these tools appear in **Activity** under **Record**,
**Setting changes**, with the values before and after and the conversation
that made them. Changes to the turn graph, secrets, plugins, surfaces and
remembered answers, and what an agent does in your place, have records of
their own kinds in the same audit trail.

Creating or deleting a topic, deleting a conversation, attaching or archiving
reference material and capturing a recovery export are recorded there too, and
the record stays when the conversation is deleted. So are branching a
conversation, setting a branch aside, stopping a turn and creating a surface,
in the record of the conversation they were done to. Each names the agent and
its conversation where an agent did it.

Resuming a workflow run is in the audit trail, but the record does not say
whether you or an agent asked for it. Nor does the record of what Swage found
by asking a model what it can do. Starting a conversation and restarting the
gateway have no record of their own, whether an agent or you do it. For all of
these, an agent's call is still in the record of its own turn.

## Effort

Reasoning effort is expressed as a single provider-neutral vocabulary of seven
levels: `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`. The gateway
resolves the chosen level once per turn against the model's declared capability,
so every provider adapter receives a control it can express on the wire — no
adapter re-interprets the intent.

### Setting effort

Effort can be set in three places, checked in this order:

1. **Per-turn override**, passed by a workflow or for work handed to another
   agent. A helper on the conversation's model starts at the effort chosen for
   the conversation. One on another model, or whose conversation chose none,
   starts at its model's default.
2. **Session level** — the effort chosen for the session, stored in its
   metadata and used for every turn in that session unless overridden. The
   session-creation request's `effort` field sets it, `GET
   /api/conversations/{id}/effort` reads it, and `PUT
   /api/conversations/{id}/effort` changes or clears it at any point; a change
   reaches the session's next turn, never one already running. The composer's
   **Effort** menu does both: before the first message it goes with the
   session's creation, afterwards each choice is applied at once. **Model
   default** leaves it unset, and names in brackets the level that default
   comes to for the composer's chosen model, or **unknown** where neither the
   model's entry nor its listing gives one. An agent granted `session_effort`
   can read and change its own session's effort the same way, and tells you
   first where the change costs the prompt cache. Every change is recorded in
   the audit trail with the effort before and after it.
3. **Model default** — the `default_effort` field on a model's catalogue
   entry, or, where the entry sets none, the default level the provider's
   [model listing](interfaces-and-tooling.md#what-a-model-listing-declares)
   declares, unless the model's effort control excludes that level. Used at
   turn time when neither the call nor the session supplies effort.

When none of these supplies a value, no effort control is sent.

Only an effort the person chose is stored with the session. A model's default
effort is read from whichever model serves each turn, so a session whose model
is replaced takes the new model's default.

The composer's **Effort** menu offers what the composer's chosen model takes:
**Reasoning off** and **On** for a model whose reasoning only switches, the
model's own levels where it has levels, and no menu where the model takes no
effort setting or nothing describes the model. A session's effort that its
model does not offer, or whose model nothing describes, is still shown so that
it can be cleared. Before a session exists, choosing another model returns a
choice the new model does not take to **Model default**. For a session under
way, choosing another model in the composer changes nothing yet: the message
sent with it makes that model the session's, and the gateway then returns a
stored effort the new model does not take to the model's default, in the audit
trail like any other change. Choosing the session's own model again keeps its
effort, shown as not offered where that model lacks it, so that it can be
cleared. A session open in more than one place follows a change made in any of
them, and a change still on its way when you leave and return to the session
shows how it ended.

On some providers a request at another effort than the one before loses the
provider's prompt cache, so the next request pays for the whole conversation
again. Where the session's model says so, or nothing describes the model, the
composer asks before changing the effort of a session under way, and changes
it only once the person confirms; choosing another model drops a question
still open. With another model chosen in the composer but not yet sent, the
change still reaches the session at once, on the model it is on, so the
composer asks where that model's cache would be lost. While a change is on its
way the composer shows **Updating effort…** and you cannot send, so a reply
never starts at the effort you have just changed. Your message stays in the
box; send it once the change has landed or failed. Whether a model says so is
its `effort_change_costs_cache` capability, set on the model's row in
**Settings → Providers** (**Prompt cache after an effort change**) or under
`[models.entries.<model>.capabilities]`. Where the row sets nothing, the
provider's model listing can answer for the model (see [What a model listing
declares](interfaces-and-tooling.md#what-a-model-listing-declares)). Where
neither does, the answer is yes for every model on a provider that speaks
Anthropic's API, and for a Claude model wherever else it is served, such as
OpenRouter (`anthropic/claude-…`), Bedrock (`anthropic.claude-…`, or a
regional profile such as `us.anthropic.claude-…`) or Vertex AI, since
Anthropic's prompt cache keeps no message across a change to a request's
thinking settings. For any other model it is no.

A default effort is sent only where the model is served an effort control; one
the model's provider listing no longer gives it is kept, shown unavailable in
Settings, and sent as none.

The web UI's **Settings → Providers** panel shows a **Default effort**
dropdown on each model that is served an effort control, or that has a default
of its own. It offers the levels the model's control takes as asked. Its first
choice, **Model default**, sets none: it names the listing's level, as in
**Model default (High from listing)**, where the listing declares one, and
otherwise no effort is sent. A level the model is no longer served stays shown
as unavailable while it is set. The same setting can be written in
`config.toml`:

```toml
[models.entries.sonnet]
provider_id = "anthropic"
model_id = "claude-sonnet-5-5"
default_effort = "high"
```

### How resolution works

Each model has an effort control — an `EffortCapability` — taken from, in
order: the catalogue entry's own `capabilities.effort`; what the provider's
model listing declares; and, where neither declares one, the provider
adapter's built-in declaration for the models it serves. Where the entry sets
none and the listing says only that the model reasons, the built-in
declaration comes before the listing. A declared control the provider's
requests cannot carry gives the model no effort control. A control takes one
of five shapes:

- **Named levels** — the control takes specific levels from a fixed set and
  optionally supports a true disable (`off`).
- **Budget** — the control takes a numeric thinking-budget in tokens; the
  six non-off levels spread monotonically across the declared range. `off`
  is handled separately — it sends the model's own disable when available,
  or clamps to the minimum budget otherwise.
- **Switch** — the control only switches reasoning on or off: every level but
  `off` switches it on at the model's own depth, and `off` switches it off. On
  an OpenAI-compatible provider it needs a request field that carries the
  switch (see [Where a request carries
  effort](interfaces-and-tooling.md#where-a-request-carries-effort));
  OpenRouter switches it through its own `reasoning.enabled` where the model
  names no field; a plugin adapter is handed the switch as it is. Other
  providers cannot carry it.
- **Off only** — reasoning can be switched off and nothing else can be asked
  for. Any other level is left out of the request, and the turn's record says
  so.
- **None** — no effort control exists; the intent is omitted.

The resolution rules are:

- A level the model supports natively passes through unchanged.
- An unsupported level clamps downward to the nearest supported level, or to
  the lowest available level if nothing lower exists.
- `off` sends the model's own disable when it has one; otherwise it clamps
  honestly to the lowest supported level.
- A budget-only model receives a proportional budget — a higher intent never
  resolves to a smaller number.
- A capability that cannot be honoured (an empty level set, an inverted budget
  range) is refused at configuration load, not at resolution time.

### What the adapters declare

| Adapter | Levels | Can disable |
|---|---|---|
| Anthropic | Per model, as Anthropic documents it: `low` to `max` with `xhigh` on Fable 5, 5.1 and 5.2, Mythos 5, 5.1 and 5.2, Opus 5 and 5.5, Sonnet 5 and 5.5, Haiku 5.5, and Opus 4.7 and 4.8; `low` to `max` without `xhigh` on Mythos Preview, Opus 4.6 and Sonnet 4.6; `low` to `high` on Opus 4.5. A Claude model not on Anthropic's list has no control | Yes, except on Fable, Mythos (Preview included), Opus 5.5 and Sonnet 5.5 |
| Chat Completions and Responses (OpenAI), OpenRouter | Per model: see [OpenAI's models](#openais-models). Other models declare no control | Per model |
| Google | Budget: ids starting `gemini-2.5-flash-lite` `512`–`24576` tokens, other ids starting `gemini-2.5-flash` `1`–`24576` tokens | Yes (those ids only; other Google models declare no control) |
| Codex | Those of `low`, `medium`, `high` and `xhigh` that [OpenAI's models](#openais-models) gives the model | No |
| Antigravity, Claude subscription | None of its own: the program's list of models says which levels each takes | No |
| Plugin | None of its own: a plugin adapter's `models()` declares each model's control, as a listing does | — |

#### OpenAI's models

| Model id | Levels | Can disable |
|---|---|---|
| `gpt-5`, `gpt-5-mini`, `gpt-5-nano` | `minimal` to `high` | No |
| `gpt-5-pro` | `high` | No |
| `gpt-5.1` | `low` to `high` | Yes |
| `gpt-5.2`, `gpt-5.4`, `gpt-5.4-mini`, `gpt-5.4-nano`, `gpt-5.5` | `low` to `xhigh` | Yes |
| `gpt-5.2-pro`, `gpt-5.4-pro`, `gpt-5.5-pro` | `medium` to `xhigh` | No |
| `gpt-5-codex`, `gpt-5.1-codex`, `gpt-5.1-codex-mini`, `o1`, `o3`, `o3-mini`, `o4-mini` | `low` to `high` | No |
| `gpt-5.1-codex-max`, `gpt-5.2-codex`, `gpt-5.3-codex` | `low` to `xhigh` | No |
| `gpt-5.6`, `gpt-5.6-luna`, `gpt-5.6-terra`, `gpt-5.6-sol`, `gpt-6-luna`, `gpt-6-sol`, `gpt-6.1-terra` | `low` to `max` | Yes |
| `gpt-6.1-sol`, `gpt-6.2-sol`, `gpt-6.3-astra` | `low` to `max` | No |

An id with `openai/` before it or a date such as `-2026-01-31` after it counts
as the model it names.

#### Declaring a model's control

A catalogue entry's `capabilities.effort` overrides both the listing's
declaration and the adapter's for that model, so you can declare the control
of a self-hosted or proxied model. **Change supported effort** on the model's
row in **Settings → Providers** sets it too.

Loading the configuration refuses a model row whose own `capabilities.effort`
declares a shape its provider's requests cannot carry, naming the row. Named
levels go with an Anthropic, OpenAI (Chat Completions or Responses) or
OpenRouter provider, and a thinking budget with a Google one. Off only goes
with any of these. A switch goes with OpenRouter, or with an OpenAI-compatible
provider when the row names the request field that switches it. On an
OpenAI-compatible provider, a row that declares a switch and names no request
field at all is not refused, and the model has no effort control until the
provider's listing names the field; one that names its effort's fields but no
switch field is refused. A plugin adapter's provider takes every shape, and a
Codex, Antigravity or Claude subscription provider named levels without `off`.
A control the provider's listing declares is never refused this way: one the
provider cannot carry gives the model no control.

A default effort is refused when the configuration loads only where the
entry's own `capabilities.effort` means no request would carry it: the entry
gives the model no control, or Off only with a default other than `off`.
Setting or changing a default effort in Settings, or through `model_provider`,
is refused by the same test against the control in force, wherever that comes
from.

### Audit trail

Every turn that resolves effort records the outcome in the assembly report
under `provider_visible.effort`: what was requested, what control the adapter
sent, and — when the two differ — what the request was clamped to and why.
The web UI's
[turn context inspector](interfaces-and-tooling.md#turn-context-inspector)
shows it under **Effective request**, and `GET /api/turns/{id}/context`
returns it.

## What agents are available

A fresh installation includes **Assistant** (`gateway`) and **Memory
curator** (`memory-curator`). The curator is visible in agent settings but
cannot be selected for a new session. A shipped workflow's internal roles
are not standalone agent definitions.

The new-session picker lists the starting agent first, then every other agent
you can choose in the topic, **Assistant** among them: the topic's own
alongside the global ones, or in **General**, General's own alongside the
global ones. A topic's own definition, or General's, hides a global definition
with the same id. The `agent_id` field when creating a conversation takes the
id of any agent in that list, `assistant` for Assistant, or `default` for the
starting agent, which is also what leaving it out gives; other choices are
refused. The same rule governs every other place a caller names an agent to
run: a delegation from a conversation, a delegate message sent to `POST
/api/messages`, and a workflow's `agent()` call or held worker that names an
agent. A name that is not an agent id, not visible in the scope, or the memory
curator is refused before the agent's files are read. A workflow call that
names no agent runs the workflow's own bare worker.

## Operator guidance (`AGENTS.md`)

Alongside the `instructions/` directory, Swage reads a file named
`AGENTS.md` from the root of each guidance directory and folds its content
into every turn's prompt as an operator-authored instruction rule.

### Sources

Two kinds of root are checked, in this order:

1. **Config root** (`~/.swage/` or `$SWAGE_HOME`) — always read. This is
   global guidance that applies to every session.
2. **Trusted, readable workspace roots** — the active workspace and any
   workspace attachments that are both trusted and readable. Each
   contributes its own `AGENTS.md` if one exists.

A workspace root that is not trusted, or that is trusted but not readable
(e.g. a write-only attachment), contributes nothing — its `AGENTS.md` is
never read. There is no separate setting to disable global guidance.

### Ordering

Global guidance appears before workspace guidance. Both layers append after
the resolved instruction baseline (the merged `instructions/` content),
extending it without replacing it. Agent-definition instructions are part
of that baseline: they are appended to the configuration's instructions
before guidance is added, so the full chain is: configuration instructions
→ agent-definition instructions → global `AGENTS.md` → workspace
`AGENTS.md`.

### Error handling

A missing `AGENTS.md` is silently skipped. A path that exists but is not a
regular file is also skipped. An unreadable file is logged as a warning and
skipped — guidance never fails a turn.

### Visibility

The turn context inspector's prompts element shows the provenance of each
instruction rule by hierarchy level. Operator guidance from the config root
appears as "Global"; guidance from workspace roots appears as "Topic".

## Search configuration

To enable web search, configure a SearxNG instance in `config.toml`:

```toml
[tools.search]
provider_type = "searxng"
base_url = "http://localhost:8080"
```

Swage asks the instance for JSON, so its own settings must allow the `json`
format; where they do not, every search fails. SearxNG is the only supported
backend. `provider_type` and `base_url` are the only search configuration
fields; `base_url` names your SearxNG instance. Unsupported provider types and
unrecognised keys are refused when configuration loads and when settings are
saved. To set it in the web UI, open **Settings → Tools**, switch on **Enable
web search** under **Web search** and give the **Base URL**. Saved changes
apply to new turns.

## Tool permission model

### Permission presets

Every session runs under one of three presets. The grants still decide which
tools a session may call; a preset decides how those granted calls are
reviewed and confined.

- **Workspace** (the default) runs commands inside the per-turn sandbox and
  asks before the agent reaches a location outside its workspace or opens a
  site the browser has not been allowed, including one a page redirects to or
  a form submits to. The page's request proceeds once you allow it. If you
  stop the turn while the question waits, or the question runs out of time,
  the page stays on what it had loaded, and the agent's next browser step
  starts at once. The agent is told what happened with the next page a browser
  step reads back. Turning the sandbox off in Security changes only the
  sandbox: commands then run unconfined, and nothing more asks than with it
  on. A turn meant to run sandboxed that runs without it — the sandbox could
  not start — asks before each call that can change something. With the
  sandbox or without, it asks before a call that widens what later work can
  reach, such as installing a plugin (see [Configuration in
  conversation](#configuration-in-conversation)).
- **Read-only** refuses every call that would change something — file edits,
  commands, browser actions — and any location outside the workspace or new
  site, except a site whose page
  [you handed back yourself](interfaces-and-tooling.md#using-a-website-yourself).
  Calls that only read, browsing allowed sites included, still run.
- **Unrestricted** asks for no permission and runs commands without the sandbox. A
  location or site it reaches without asking is still recorded in the audit
  trail.

A new session takes its scope's default: `permission_preset` in a topic's
configuration over the install's, which can also be set under **Settings →
Security**. The session keeps that preset when the default later changes.
Switch a session from the **Permissions** menu in the conversation's session
bar. A switch to unrestricted waits on a question, shown by the same card as
every other question and to every client the conversation is open in, until
you answer it; "don't ask again" is remembered like any other answer. Each
switch, and each refusal, is recorded in the audit trail. A switch to
read-only, or away from unrestricted, stops the turn the conversation is
running, and the conversation says that the change stopped it. After a switch,
a browser page the session left open is held to the new preset: a site it
opened under the old one is decided again, unless the browser's allowed sites
or a remembered answer cover it, or you handed its page back to the agent
yourself. A process a plugin kept for the session stops, and starts under the
new preset when it is next needed.

What an agent starts is held to the preset of the session the agent is
working in, as that preset stands when the work starts:

- **A helper, or a conversation an agent opens,** starts under its scope's
  default or the agent's preset, whichever allows less. So does any helper
  that one starts in turn.
- **A workflow's workers** run under the preset of the session that started
  the workflow, read again for each piece of work.
- **A message an agent sends to another conversation, or a helper it
  continues,** is worked on under that conversation's preset or the agent's,
  whichever allows less. The conversation keeps its own preset for what you
  send it.
- **A schedule an agent made, changed or resumed** follows the session it did
  that in each time it runs, and so does the script it runs first. Once that
  session is deleted, the schedule keeps to the preset the session had when
  the agent did it. Editing the schedule yourself does not lift the limit:
  make the schedule again to have one without it.

Switch a helper's own session yourself and your choice stands for that helper.
A switch that stops the conversation's turn stops the helpers that turn
started too. Other work already under way finishes under the preset it began
with; to end it sooner, stop it.

### Skipping questions

One line in a `config.toml` has Swage allow everything it would otherwise ask
you about: approvals, locations, sites and hooks. Write it at the top of the
file, above the first `[table]`:

```toml
dangerously_skip_permissions = true
```

In the install's `config.toml` it covers every session, once the gateway has
restarted. In a topic's or an agent's `config.toml` it covers the sessions
there, from their next turn. A topic cannot turn it off while the install has
it on. Settings has no control for it, but **Settings → Security** says
**Questions: skipped** where it is on.

The grants still apply: the agent's allow list, bundles and explicit denies
hold, and a read-only session still refuses changes.

### Default grants

A fresh configuration allows all tools (`allow: ["*"]`) but the eight [a
wildcard leaves out](#tools-a-wildcard-leaves-out). It denies none and
requires approval for none: inside the workspace, the sandbox and the preset
decide what runs. A `require_approval` list adds a review to a granted tool —
an attended session pauses each call until you approve or reject it. A Python
program's own calls through the `swage` module meet the same review: a call
that needs one asks its own question, apart from the answer given for the
`python_execute` call. A turn nobody attends, or one that skips questions,
reviews neither. A [schedule's
script](interfaces-and-tooling.md#scripts-in-schedules) that would meet a
review does not run at all. A `require_approval` list in a global, topic or
agent config file replaces it rather than adding to it. An agent definition's
permission overlay narrows grants only; an explicit `require_approval` field
is refused before saving.

### Tools a wildcard leaves out

Eight tools can loosen what holds an agent back, act in your place or change
the credentials your services use. `*` never grants one of them:

- `security_settings`, `settings`, `channel` and `turn_graph`, which the
  shipped `configuration` bundle lists;
- `secret`, `conversation_turn`, `pending_question` and `workflow_question`,
  which no shipped bundle lists.

An allow list grants one by its own name, or by the name of a bundle that
lists it. Two allow lists can apply to an agent, and it has the tool only
where both of them grant it:

1. The installation's, **Tool allow rules** under **Settings → Tools**. An
   `allow` list under `[tools]` in a topic's or an agent's own `config.toml`
   takes the place of this one there.
2. The agent definition's, where the definition sets tool permissions.
   A `*` in it does not count as naming the tool, and neither does a
   definition that only denies tools.

For example, to give an agent called Steward every tool `*` grants, and
`settings` as well, put `*` and `settings` in **Tool allow rules**, and give
Steward's definition `"allow": ["*", "settings"]`. With `settings` missing
from either list, Steward is not offered the tool at all.

A name in **Tool allow rules** also gives the tool to every agent whose
definition sets no tool permissions of its own, the shipped **Assistant**
among them. To give it to one agent alone, put the `allow` list in that
agent's own `config.toml` instead (see [How the overlay
works](#how-the-overlay-works) for where it is) and name the tool in its
definition as well.

### Finding a tool in Settings

**Tool allow rules**, **Tool deny rules** and each bundle under **Tool
bundles** are lists you add to from the tools this installation has: Swage's
own, those offered only where named, and those of each plugin that is
serving. Type in the field under a list to find a tool by its name or by what
it does, and each tool says what it does beside its name. The arrow keys move
through the matches and Enter takes the one marked.

A list also takes what no tool is called. Type it and choose the entry that
adds it as typed, or leave the field. Both lists take bundle names.
Use `*` in **Tool allow rules** or a pattern such as `browser_*` in
**Tool deny rules**. An entry that names no
tool the installation has, such as a tool of a plugin since removed, stays in
its list and says so until you remove it.

When you rename a bundle, the allow and deny rules that name it take the
new name: the ones on this page, in the `config.toml` of each topic and
agent, and in agent and task definitions. Once the rename is saved, the page
lists the topics, agents and tasks whose rules changed. A tool that shared
the original name stays on the list under its own name, even if it is
switched off. A deny rule that already has the new name starts to withhold
the bundle's tools, and the page tells you where. An allow rule that already
has it stops the rename, since it would allow tools it does not allow now.
Where a rule cannot follow, Swage saves nothing and tells you which rule it is
and what to write.

The page says in each save which bundles it renames, so you can also change a
bundle's tools as you rename it. An API client can say the same in
`renamed_bundles`. A save without it, an agent's included, has to show the
rename by its tools: send the new name first and the change to its tools
after, and rename two bundles that hold the same tools one at a time.

Removing a bundle that a topic's, agent's or task's rule names is refused
until that rule lists its tools instead, or no longer names it. The bundle
stays on the page: choose **Keep bundle**, or change the rule and choose
**Try again**.

Wait for **All changes saved** before reusing a name. If a rename fails,
you can put the original name back on the bundle with its original tools.
If you removed a bundle by mistake and the removal has yet to save, type
its name under **Tool bundles** and choose **Restore saved bundle**.

Approval rules do not follow a rename. A bundle that one names, in
**Settings → Security** or in a `config.toml`, keeps its name until you change
that rule. To go on being asked about its tools, list each of them in the rule
in place of the bundle, then rename it.

The other settings that name something the installation holds work the same
way: the judge's model, the context assembly, the voice provider and its two
models, and the schemes an image reference may arrive under. Each takes a name
its list does not hold, except that a context assembly nobody has written is
refused. A judge's model that is not among your models is saved but judges
nothing. Text typed into one of these fields is taken when you press Enter or
leave the field.

### Tools a definition names but does not get

An agent definition can name a tool that another rule withholds. **Settings →
Agents** lists such names under **Tools it does not get**, each with the rule
that withholds it and what to change:

| Why | What to change |
|---|---|
| The tool is not allowed on this installation | Name it in **Tool allow rules** under **Settings → Tools** |
| **Tool deny rules** withhold it | Change the rule under **Settings → Tools**, which may be a pattern that matches the name |
| The topic's or the agent's own `config.toml` withholds it | Change the rules under `[tools]` in that file |
| The definition allows one of the **Tool bundles** in **Settings → Tools** by its name | Name the tools you want from it one by one in the definition |

A name under two rules needs both changed. `*` is listed only where it gives
none of the tools it stands for. A tool the definition itself denies is left
out.

The agent is told of these tools as its turn opens, and asked to say so when its
work needs one. An agent that creates or edits a definition is told of them too.
The [turn context inspector](interfaces-and-tooling.md#turn-context-inspector)
shows them for one turn.

### Resolution order

The dispatcher combines the turn's deny list with the install's current
deny list. Changes saved in Settings apply to new turns. The dispatcher
checks permissions in this order:

1. **Deny list.** A tool name, bundle or glob pattern in `deny` rejects every
   matching call.
2. **Allow gate.** The tool must appear in `allow`, either by direct name,
   the `"*"` wildcard, or through a named bundle that expands to include it.
   If no match is found, the call is rejected.
3. **Approval check.** In an attended session, if the tool matches a
   `require_approval` entry, the call pauses for human approval before
   proceeding. Unattended turns pass tool and hook review automatically.
   A request beyond the turn's location grants is decided before it runs:
   an attended session asks the person unless a configured judge is
   confident, and an unattended one is refused unless the judge allows it
   (see [Requests beyond the grants](#requests-beyond-the-grants)).
4. **Allowed.** The call proceeds.

Because the allow gate precedes the approval check, `require_approval`
entries never grant access on their own. They only gate tools that are already in the
allow set. An approval entry for a tool that is not allowed is inert — the
tool is rejected at step 2 before the approval check at step 3 is reached.

### What happens when an agent restricts its allow list

When an agent definition sets a narrow allow list — say `allow:
["knowledge_search", "knowledge_orient"]` — the overlay intersects it with the
config's default `["*"]`. Since `*` on the config side defers to the overlay,
the effective allow becomes just those two tools. The [tools a wildcard leaves
out](#tools-a-wildcard-leaves-out) are the exception: the config's `*` does
not cover them. Setting `allow: []` yields zero permitted tools — a fully
locked-down agent.

## Dispatch-bound grant intersection

When an agent delegates work to a child — through a workflow dispatch or any
other delegation path — the child's effective permissions are confined to
what every agent in the dispatch chain was itself permitted. Permissions can
only narrow as the chain grows; a child never gains access its parent lacked.
Its [permission preset](#permission-presets) is held to its parent's in the
same way.

### How the lineage builds

Each delegation records the sending agent in the child's lineage. When the
child's turn starts, every agent in that lineage bounds it: each ancestor's
own configuration, including its agent definition's permission overlay, can
only take tools away from the child. A task definition an ancestor ran under,
and a list of tools a workflow gave it, bound the child the same way.

### Bundle expansion before intersection

The intersection operates on **expanded** allow sets: bundle labels are
resolved to concrete tool names through each side's own bundle definitions
before the sets are intersected. This prevents a shared bundle name from
smuggling a wider definition — if the worker's config defines
`"browsing"` as five tools and the dispatcher's defines it as two, only the
two that both sides agree on survive.

### Approval demands carry forward

Dispatch-bound intersection also handles approval requirements:

- If the dispatcher's allow list is restricted, Swage keeps only the worker's
  `require_approval` entries for tools in the resulting allow set. A wildcard
  dispatcher leaves the worker's existing entries in place, including any for
  tools the worker cannot call.
- The tools the dispatcher's own `require_approval` list names carry onto
  the worker as tools needing approval, for tools in the resulting allow
  set that the worker's policy does not already require approval for. What
  carries is that the tool needs approval: a timeout or timeout policy the
  dispatcher's entry sets stays behind, and the worker's approval defaults
  apply. No other approval requirement is added. An
  attended worker pauses for a decision. An unattended worker passes tool
  review automatically.

### Audit record

After applying all bounds, the gateway records the effective `allow`,
`deny` and `require_approval` lists. It expands bundle labels in all three lists
and retains deny patterns. The
`require_approval` list shows which calls the turn reviews under its
session preset. It is empty under unrestricted or with questions skipped.
Where a workspace turn meant to run sandboxed runs without the sandbox, it
lists every tool that can change something. The gateway attaches the record to the delegated assembly
report and emits it in the `ContextAssembled` event.
The child's model is not told these lists, which are enforced when each call
is dispatched. It is told only of tools its definition [names but does not
get](#tools-a-definition-names-but-does-not-get).

## Topic-targeted session creation

A session is created in a specific topic through a path-based endpoint:

```
POST /api/topics/{topic_id}/sessions
```

The request body is the same `CreateConversationRequest` used elsewhere
(with optional `selected_model_id`, `agent_id` and `effort` fields), or it can be
omitted entirely. The endpoint returns 201 on success or 404 if the topic is
not found.

The topic comes from the path; the body has no `topic_id` field. Any field
the request does not define, `topic_id` included, is rejected with 422.

## Sandbox isolation

When sandboxing is enabled, eligible local tool calls run inside a two-layer
sandbox that confines what the sandbox child process can reach.

The executor chooses the host/device boundary before this sandbox path. If a
session targets a non-local device, tool calls are sent to that device. On a
local device, tools that need live gateway state or host facilities execute
directly in the gateway process; tools with resolved secret parameters also
stay on the host so raw secret values do not cross sandbox IPC. These direct
host and remote-device executions do not receive the bubblewrap and Landlock
isolation described below.

### Bubblewrap

The outer layer uses bubblewrap (bwrap) for Linux namespace isolation:
PID, mount, user, IPC and UTS namespaces are unshared, and the network
namespace too unless the sandbox shares the host's network (see
*Network* below); the child dies with its parent (`--die-with-parent`).

The sandbox reads broadly and writes narrowly. Everything the host can see
is readable except the private paths it masks: SSH and GnuPG key material,
cloud and cluster credentials (`~/.aws`, `~/.azure`, `~/.config/gcloud`,
`~/.kube`), plaintext token files (`~/.netrc`, `~/.git-credentials`, the
`gh` and Forgejo token files), package-registry tokens (Cargo's
`credentials.toml` in its home, `~/.npmrc`, `~/.pypirc`, `~/.gem/credentials`, Docker's
`config.json`), the desktop keyrings and `pass` store, and the gateway's own
data root. A masked
directory reads as empty and a masked file as `/dev/null`. Of `~/.ssh`, the
files that hold no key — `config`, `known_hosts` and the `.pub` halves —
stay readable. The shipped skills' files, written beneath the data root,
are readable and runnable but not writable, and so is the folder of each
skill active in the turn. A grant that names the data
root reopens it.

Writes go only to the workspace (when its grant allows), the workspace's git
metadata where a linked worktree keeps it outside the tree, temporary space,
the shared build and package caches under the home (`~/.cache`, the `registry`
and `git` caches in Cargo's home — `CARGO_HOME`, else `~/.cargo`, the rest of
which stays read-only — `~/.npm`, `~/.local/share/pnpm/store`, `~/go/pkg`,
each moved where the tool's own environment variable says), any attachment
granted write, and any location you allowed for writing and had remembered. A
cache that does not exist yet is created before the turn where its tool is
installed, so a first fetch can fill it; a token kept inside a cache stays
masked.

A turn's sandbox follows its grants while the turn runs. A folder attached
to the topic, detached from it, or whose trust is changed part-way through a
turn is in place for that turn's next command, as it would be for a turn
started then. The folder the turn is working in is the exception: detach it,
or revoke its trust, and the turn's next command is refused, since the turn
keeps its working directory and that directory is no longer granted; the
next turn works in the topic's remaining default folder, or in its scratch
directory if there is none. The file tools follow the same change at their
next call: one that reaches into a folder you took away asks you, as it would
for any place the agent was not given. A place you allowed in answer to a
question stays open. An agent delegated to work in a folder loses it in the
same way. Each such change of a running turn's sandbox is in the audit
trail as a `sandbox_policy_changed` event, with the policy it changed to.

The child receives only named settings from the gateway's environment, listed
under [Configuration](#configuration), and no provider credential unless you
name one there. Nothing inside the sandbox calls a model: the child runs the
turn's tool calls, and the gateway makes every model request itself.

### Git on the operator's behalf

Sandboxed git runs on the operator's own system and global git
configuration, located as the gateway's environment locates it, together
with the repository's own. Configuration carried in the gateway's
environment (`GIT_CONFIG_PARAMETERS`, `GIT_CONFIG_COUNT`) and repository
selectors (`GIT_DIR`, `GIT_WORK_TREE`) do not cross into the sandbox.

Authentication goes through the operator's agent and credential helpers, never
through key or token files inside the sandbox. Over SSH, the sandbox is given
the operator's SSH agent (`SSH_AUTH_SOCK`), and ssh reads the system's
configuration and the operator's own `~/.ssh/config`, with the files they
include. Inside the sandbox's user namespace a file owned by root or another
user shows as owned by nobody, which OpenSSH refuses, so the sandbox shows
each such included file as a copy owned by the operator. Over HTTPS, the
sandboxed git's one credential helper asks the gateway through the turn's
private socket, and the gateway runs `git credential fill` on the host, so the
operator's own helpers answer with their own stores. A secret registered with
the gateway is never an answer to git. Nothing prompts, and every lookup is in
the audit trail.

Git over SSH works in the sandbox only while the SSH agent the gateway was
started with holds a key, so load one with `ssh-add` in your own shell. `swage
gateway start` and `status` tell you when it holds none. The sandbox cannot
add to `~/.ssh/known_hosts` either: connect to a new host once from your own
shell and check its key there.

A sandboxed command can also ask the gateway for a stored login by name, over
a private socket of its own, where the agent running it may use that login. No
other secret is given to it. See [Logins in
programs](interfaces-and-tooling.md#logins-in-programs).

Commit signing runs on the host: when the operator signs commits with SSH
(`gpg.format ssh` and a `user.signingkey`), the sandboxed git is configured
to sign with the `swage` binary as its signing program and with the
operator's public key as a literal; the program forwards each payload to
the gateway, which signs with the operator's key — the private file beside
the public one, or the operator's agent — and records every signing in the
audit trail with the key named and the turn attributed, under its
fingerprint. The configuration is read as the turn's workspace sees it,
conditional includes and all. A key the operator has not configured is
refused, and a host that cannot sign — a key with no readable public half,
a key named by a key command, a signing that waits on a hardware token or
a passphrase — fails the commit with the cause rather than leaving it
unsigned. An operator who signs with OpenPGP is served the same way: the
sandboxed git's signing program forwards each payload, and the gateway
signs with the operator's own `gpg` (`gpg.openpgp.program` or
`gpg.program`, read from their global or system configuration and the
files it includes, never from the repository's) and key — `user.signingkey`, or the committer identity git
signs as without one — through their gpg-agent; the keyring stays masked.
A format the host cannot forward (`x509`) fails the commit with that
cause, which the gateway log also gives at the turn's start.

### Network

A sandboxed command reaches the network as the host does, through the
operator's own proxy settings where there are any. `sandbox.network`
confines it, for the install or a topic, in `config.toml` or under
**Settings → Security** (which offers `open` and `none`):

| Value | A sandboxed command reaches |
|---|---|
| `open` (default) | the host's network, directly |
| `none` | nothing beyond its own loopback |
| `proxy` | only the gateway's recording proxy |

Under `proxy`, every destination is recorded in the audit trail as an
`egress_connection` event. A host matching `sandbox.egress_hosts` (an exact
host, or `*.suffix` for a host and every name beneath it) is reached. Any
other host is put to the request judge, a model you name to decide such
requests, and without its yes the connection is refused. The judge is off
until you name one (see [Requests beyond the
grants](#requests-beyond-the-grants)), and with none only the listed hosts are
reachable. A host you take off the list is like any other from the next turn,
for a command, a Python run and a plugin's process: the judge, if you have
one, is asked about it. No connection made before that stays open: a command
and a Python run end with their turn, and a plugin's process that is kept for
later calls loses its connections when the turn that called it ends. The
browser an agent drives goes by its own list of sites and not by this one.

### What a command cannot do as you

The gateway takes a request from its own machine as yours, and programs you
run take instructions from anything running as you: your session bus starts
programs, Docker starts them as root. A sandboxed command, Python run, skill
script or plugin process is refused both, whatever `sandbox.network` says:

- **The gateway's own API.** With the network `open`, the kernel refuses a
  connection to the gateway's port. The refusal is of the port number, on
  this machine and any other. Under `proxy`, the recording proxy
  refuses every address of this machine at that port, listed in
  `egress_hosts` or not. Under `none` there is nothing to reach. The browser
  an agent drives is refused it too: no page opens or fetches any address of
  this machine at that port, by any name, though you list the host for the
  browser, and the gateway turns away a WebSocket a page opens to it. Nor can a
  page have the browser fetch the gateway ahead of a click. A listed host's
  other ports, such as a development server's, open.
- **Local (Unix) sockets.** The session and system buses, Docker, Podman and
  containerd, a database's socket, a terminal multiplexer, the display: all
  are refused. A command reaches the servers it starts itself, sockets in the
  folders its turn was given, your SSH agent, and the system's lookups of
  host names, users and groups.

Everything outside the sandbox works as before: the `swage` command, the web
UI, pairing, your own scripts, reverse proxies and tunnels.

Where a command's output shows that it was refused one of these, its result
tells the agent that the sandbox refused it and what you could change. It is
told of a host the recording proxy turned it away from, too, and so is a
plugin's tool that fails after connecting to one, where the call or its
failure names the host.

To let commands use a service through its local socket, add the socket, or a
folder of them, to **Local sockets** under **Settings → Security**, for the
install or a topic. An agent granted `security_settings` can add it too. The
list is `local_sockets` in that scope's `config.toml`:

```toml
[sandbox]
local_sockets = ["/run/postgresql", "~/.colima/default/docker.sock"]
```

A folder you list gives commands the sockets in it. Where the sandbox hides the
folder, as it does `~/.gnupg` and Swage's own data folder, a command sees those
sockets there and none of the other files, and a private folder inside it stays
closed. A socket made there later, or made again as its service restarts, is
reached from a turn's next command.

A command has a `/tmp` of its own, so name a socket kept in the machine's
`/tmp` itself, such as `/tmp/.s.PGSQL.5432`, or a folder beneath it. Naming
`/tmp` does not show a command the machine's `/tmp`; it only lets the command
connect to sockets in a folder beneath `/tmp` that its turn can already see,
such as a workspace or a `TMPDIR` kept there.

What listens on a socket runs outside the sandbox, with its own reach. A
folder you list is searched for sockets six folders deep. A command finds the
session bus through `DBUS_SESSION_BUS_ADDRESS`, which the sandbox leaves out,
so a command that uses `systemctl --user` needs that name in
`sandbox.environment_passthrough` as well as the bus's socket listed. Naming
Docker's (`/run/docker.sock`) lets a command start a container that can read
and change anything on the machine, the gateway's data included.

These refusals need a recent kernel with Landlock and seccomp enabled:

| Refusal | Linux | On an older kernel |
|---|---|---|
| The gateway's port, with the network `open` | 6.7 | Not refused, and you are told |
| Local sockets with no file, such as an X display's, with the network `open` | 6.12 | Not refused, and you are told |
| Local sockets made after the sandbox started, or outside `/run` by a server that named them relative to its own folder | 7.1 | Not refused, and you are told; the others the gateway finds are hidden from the sandbox as it starts |

Where one is missing, `swage gateway start` and `status`, the gateway's log at
start and a notice in the web UI say what a command can do because of it and
how to close it: a newer kernel or, for the first two, `sandbox.network` set
to `none` or `proxy`. A topic or an agent can open the network, or turn the
sandbox on, where the install does not, so the notice goes by every scope's
settings and names those whose network is open. Where the sandbox cannot start
and a turn runs without isolation, none of these depends on the network
setting and no socket is hidden, and the notice says so.

The sandbox does not keep a command from everything:

- It can read every file you can, other than the private places listed above,
  your session's runtime directory, and the machine's `/tmp` and `/dev`, in
  place of which it has its own.
- With the network `open`, it can use any other service on this machine or
  your network that answers on a TCP or UDP port without asking who is
  calling. One that passes requests on, such as a reverse proxy in front of
  the gateway, a tunnel's local end or an HTTP proxy, passes on a command's
  too. Another Swage gateway on the same machine is such a service.
- It can ask your SSH agent to sign in as you wherever your key is accepted,
  this machine included if it runs an SSH server that accepts it.
- A turn that runs without the sandbox is not held by it. With the sandbox
  turned off, or under **Unrestricted**, a command can do whatever you can.

### Landlock

The inner layer applies Landlock — a kernel-enforced access-control
mechanism — with the same write set: everything is readable
and executable, and only the paths above are writable. It supports ABI 1
(Linux 5.13+), ABI 2 (5.19+, adding the `REFER` permission), ABI 3
(6.2+, adding `TRUNCATE`), ABI 4 (6.7+, refusing TCP ports), ABI 5 (adding
`IOCTL_DEV`, which restricts device ioctls), ABI 6 (6.12+, refusing local
sockets with no file) and ABI 9 (7.1+, refusing local sockets by path), and
applies what the kernel offers on one that predates some of
it. Landlock restrictions are irrevocable within the process.

On the host's network, the port refusal comes with a system-call filter that
closes the ways round it: a command cannot open MPTCP or SMC sockets, send
data with a TCP fast open, or use io_uring, and a 32-bit x86 program that
makes its network calls through the old `socketcall` has no network.

### Configuration

Sandboxing is on by default, so the gateway host needs
[bubblewrap](https://github.com/containers/bubblewrap) installed. These
config options govern sandbox behaviour:

| Option | Default | Effect |
|---|---|---|
| `sandbox.enabled` | `true` | Whether to set up sandbox isolation for each turn |
| `sandbox.allow_degraded_execution` | `false` | Whether to allow unsandboxed execution after sandbox setup fails |
| `sandbox.network` | `open` | What a sandboxed command reaches on the network (see *Network*) |
| `sandbox.egress_hosts` | `[]` | Under `network = "proxy"`, the hosts reached without the judge: **Hosts reached without asking** under **Settings → Security**, shown there only with that network |
| `sandbox.local_sockets` | `[]` | Local sockets, or folders of them, a command may also connect to (see *What a command cannot do as you*) |
| `sandbox.environment_passthrough` | `[]` | Names of the gateway's environment variables a command is also given |

A command an agent runs never inherits the gateway's own environment,
sandboxed or not. It is given the program path, home, user, shell, locale,
terminal, time zone and temporary directory; the XDG, Cargo, Rust, Go, uv and
npm locations; the git configuration selectors; your SSH agent, so `git push`
over SSH works with the sandbox on or off; and, where it reaches the host's
network, the proxy variables. Any other variable the gateway was started with,
the secret store's key and provider keys included, stays with the gateway
unless you name it in `environment_passthrough`. A command run with the
sandbox off, and each program of yours the gateway runs on a sandboxed
command's behalf — your git credential helpers and signing program — also gets
your session bus, runtime directory and GnuPG home, so a credential helper
that keeps its token in your desktop keyring, or a commit signed through your
GnuPG agent, works as it does in your own shell. The driven browser always
gets what a command does with the sandbox off. To give all of them another
variable, name it in `environment_passthrough`, in the install's
`config.toml`; the list is read once, when the gateway starts, and a topic's
or an agent's `config.toml` that sets it fails to load. Every name on the list
is passed as it stands, with no exception for credentials: naming a provider
key or the secret store's key there hands it to every command. The programs of
an Antigravity or Claude subscription provider are the exception: they are
given none of the list, so that a key on it is never billed for a turn meant
to run on your subscription. To have Claude Code use a gateway or a key, see
[Claude Code on a gateway or a
key](interfaces-and-tooling.md#claude-code-on-a-gateway-or-a-key).

```toml
[sandbox]
environment_passthrough = ["JAVA_HOME", "PIP_INDEX_URL"]
```

With sandboxing disabled, local gateway turns, Python included, run without
sandbox isolation, and each turn's record says the sandbox was switched off
(`sandbox_disabled`), which is distinct from degraded execution after a
sandbox failed to start. `allow_degraded_execution` is not required for
this configuration choice.

The audit trail records each change to the security checks — the sandbox, its
network, the hosts and local sockets it lets commands reach, the variables it
passes them, the approval list, the preset new sessions start under, whether
questions are skipped, and the access gate — once, as a `configuration_change`
event holding the settings before and after and saying which way each check
moved (relaxed, restored, and so on). A change saved under **Settings →
Security** is recorded when it is saved. That page lists each check that
stands below what Swage ships with, and says that every shipped check is in
force only where none does. A local socket allowed to sandboxed commands
counts as one, and so does a variable of the gateway's environment passed to
every command. The installation's page also names each topic that has relaxed
a check of its own. The gateway records an edit to the install's `config.toml`
when it restarts with the changed settings. An edit to a topic's or agent's
file is recorded on the first tool build that uses it. A turn that runs with
the sandbox off records so on the turn itself, and adds no such event.

To turn sandboxing off for a topic, add this to its `config.toml`:

```toml
[sandbox]
enabled = false
```

### A machine that cannot sandbox

The gateway checks once, when it starts, whether this machine can run the
sandbox: bubblewrap on the gateway's `PATH`, and able to start a sandbox
here. Where it cannot, the gateway's log, `swage gateway start`,
`swage gateway status` and a notice across the web UI say what stops it and
give the two ways out:

- **Make the sandbox work** — install bubblewrap, or let it start a
  sandbox on this machine, and restart the gateway.
- **Run this install without the sandbox** — the notice's *Run without the
  sandbox* button, *Sandbox: Off* for the install in Settings → Security, or
  `enabled = false` under `[sandbox]` in the install's `config.toml`. It is
  recorded as a security relaxation, and Settings → Security turns it back on.

Until one is taken, an attended conversation under the **Workspace** preset
asks before a turn runs without sandbox isolation; an attended **Read-only**
turn fails as an unattended one does. Allowing the question lets that turn
run, and lets the conversation's later attended turns run without the sandbox,
without asking again, whenever theirs cannot start; a turn whose sandbox does
start still runs in it. The approval never reaches unattended work. A refusal
leaves the turn **Failed** and the next message asks again. The question waits
until you answer it, unless you set it [a timer](#timeout-behaviour). An
unattended turn fails, naming what stops the sandbox and the ways out. A
delegation whose sandbox cannot start is refused before the delegated agent
runs at all: the delegating turn gets the refusal back as the delegation's
error, and no delegated turn exists. Setting `allow_degraded_execution` to
`true` runs such turns without the question, for attended, unattended and
delegated turns alike. A topic's or agent's own configuration can set either
setting differently from the install's, and the turn follows its own.

The audit trail tells these apart. A sandbox that failed to start is
recorded as a failed setup, whether or not anything then ran; a turn that
runs without the sandbox it was meant to have is recorded as degraded,
however it was allowed. A delegation's records belong to the conversation
and turn that delegated, so they appear when you look at that
conversation.

`python_execute` is offered on every machine, and a program runs where the
turn's commands do:

- **Run without isolation after the sandbox could not start** (the question
  allowed, or `allow_degraded_execution`): the shell and Python run on the
  host, held by Landlock to what the turn may write and kept from the
  gateway's port and from your local sockets, as far as the running kernel's
  Landlock supports; on a kernel without Landlock nothing confines them. They
  share the machine's network whatever `sandbox.network` says: `none` cuts
  nothing off, and under `proxy` only a program that uses the proxy variables
  goes through the proxy. The sockets a sandboxed command reaches stay open to
  them: your SSH agent, those in the folders the turn was given, the system's
  lookups of names, and any you list as `sandbox.local_sockets`.
- **Sandbox turned off** (`enabled = false`, or *Sandbox: Off*): both run
  on the host with no such rules.

In neither case is anything hidden that the sandbox would have masked. Where Python itself cannot run, as when no Python runtime is found,
the tool refuses each call with the reason.

On a machine that can sandbox, a turn whose sandbox still fails to start is
handled the same way: an attended turn under the **Workspace** preset asks,
and any other turn fails.

## Approval flow

When a tool call needs your say-so, the turn pauses and the question
appears in the conversation. You allow it or deny it. When you allow it,
you also choose how far your answer reaches.

### What you can be asked

| Question | When it is asked |
|---|---|
| A tool's call | The tool is on the `require_approval` list, a hook asked for a review, the call is one a session that reviews actions always asks about, such as installing a plugin (see [Configuration in conversation](#configuration-in-conversation)), or the call can change something and the turn runs without a sandbox that is switched on but could not start |
| Trusting a skill | In a sandboxed turn, a call that needs review loads a skill or runs one of an active skill's scripts directly |
| A location, for reading or for writing | A file tool reaches a directory outside the session's granted locations, or a shell command asks to use a location that needs your permission |
| Running without the sandbox | The sandbox could not start (see above) |
| A secret, on a website | The agent asks the browser to type a stored secret, and the browser's typing needs review |
| A site, for the browser | The browser is driven to a site it has not been allowed, including one a page redirects or a form submits to |
| A login | The agent wants to use a login you marked to be asked about first or, under the **Workspace** preset, any login that names no agents. A schedule's run, with nobody to ask, is refused it. Choose the agent by name [under the login](interfaces-and-tooling.md#logins) and it has the login without this question, unless you marked it |
| Using a page yourself | The agent asks you to do something on a website that only you can, such as signing in with a code (see [Using a website yourself](interfaces-and-tooling.md#using-a-website-yourself)). It is asked under every preset, since nobody else can do it |
| Switching to unrestricted | You switch the conversation to the unrestricted preset from its session bar |

### How far an answer reaches

| Scope | What is remembered | Where it applies |
|---|---|---|
| Once | Nothing after this turn | The requested action, or the rest of this turn for a location a shell command asks for |
| This session | Your answer, kept with the session | Later questions in the same session, across gateway restarts |
| This topic | Your answer, kept with the topic | Every session of that topic |
| Everywhere | Your answer | Every session of the install |

When a shell command asks for a **location**, **Allow once** opens it
immediately. The agent can use it again until the turn ends, even if you
deny another request and the command never runs. For a **login**, **Allow
once** lets only that command fetch it. The next command needs its own
permission.

Each question offers only the scopes that make sense for it. A tool's call,
a skill, a secret, a login and a location offer all four, except that a
session without a topic is never offered "this topic". A site is allowed for the session or
everywhere. Switching to unrestricted is allowed once or everywhere.
Running without the sandbox is answered for the session; running a topic or the whole install without it is a setting under
Security.

A remembered answer covers what you were asked and nothing more. Allowing one
tool says nothing about another tool, or about a location. Some tools are
asked about one action at a time, such as a click in the browser or one
operation of `settings`: the button names the action, and the answer covers
that action alone. Trusting a skill covers loading it and running its scripts
directly, for the version you were shown: changing any file in the skill's
folder asks again. Allowing a secret on a website covers that secret on that
site alone, and allowing the browser to type never covers typing a secret.
Allowing a location for reading does not allow writing to it: the first write
there asks again. Allowing it for writing allows reading as well. A location
answer covers the directory you were asked about and everything inside it, for
commands the agent runs in the sandbox as well as for its file tools, with two
limits. A private place inside it (Swage's own data root, or a store of keys
and credentials) is asked about on its own; allowing that place itself opens
it. A read-only attachment blocks a remembered write grant where that
attachment governs the path, even when the attachment is untrusted. Swage
checks the deepest covering attachment that is trusted or read-only. A more
specific trusted writable attachment can grant writes inside its own folder. A
question about a single file outside the granted locations asks about the
folder that holds it, so allowing it allows that whole folder; a private file
the folder's answer would not open, such as `~/.netrc`, is asked about by its
own path. An agent you delegate to in a topic uses the answers given for that
topic or everywhere.

The question shows the arguments of the call you are deciding about. Where the
call would type a stored secret, it also names the secret and the address of
the page it would go into. **Waiting on you** in **Activity** offers the same
answers as the conversation. While a question waits you can still send
messages, which queue for the next turn, and **Stop** the turn. Messages
still queued when you press **Stop** stay held, and your next message sends
them with it.

A denial is never remembered. Every question, from the moment it is asked,
every answer, and every remembered answer is in the audit trail.

**Settings → Security** lists every answer the install remembers under
**Allowed without asking**, with where each applies; a topic's own Security
tab lists those given for that topic and for single sessions in it. **Forget**
removes one: Swage asks again from the next turn. A forgotten location also
leaves a running turn's sandbox from its next command, and a forgotten site is
asked about at the browser's next move there.

### Timeout behaviour

A question has no timer by default: it waits until you answer it or stop the
turn, however long you are away. To give questions a timer, set **Approval
timeout** under **Settings → Tools**, or `hitl.timeout`, in seconds. When a
timer runs out the **Timeout policy** applies. **Deny request and continue**
(`reject`), the default, treats the question as refused, tells the agent, and
lets the turn go on. **Stop the turn** (`interrupt`) ends it, with no further
tool calls or completions. The question whether to run without the sandbox is
the exception: refusing it, or letting its timer run out under **Deny request
and continue**, fails the turn.

A question a turn asked does not survive a gateway restart. Every such
question still waiting when the gateway starts again expires, timer or not,
and the turn that asked it is interrupted; send the request again. The
confirmation of a switch to unrestricted belongs to the session, not a
turn: it stays open across a restart unless its timer ran out meanwhile.

Each kind of question can have a timer of its own, in a table named for the
kind — `tool_call` (which also times questions about loading a skill, running
its scripts, or typing a secret into a website), `location`, `site` (which
also times being asked to use a page yourself, and stops while you have it),
`unsandboxed` or `unrestricted` (the confirmation of a switch to the
unrestricted preset). A field the table leaves out is taken from `[hitl]`:

```toml
[hitl]
timeout = 900

[hitl.unsandboxed]
timeout = 120
timeout_policy = "interrupt"
```

A tool's own entry in `require_approval` can set a timer for its calls
alone, with an object in place of a plain string:

```toml
[tools]
require_approval = ["file_write", { tool = "shell", timeout = 600 }]
```

The object form accepts `tool` (required), `timeout` (seconds), and
`timeout_policy` for individual tools.

### Requests beyond the grants

A tool call that asks for a location outside the session's granted locations
is decided before it runs. In a turn nobody attends — one started by a script,
a schedule, a workflow, a delegation, another conversation's agent or a
message in a linked chat — the request is refused unless a judge allows it.
The agent is told to work within its folders, or to say in its reply which
location it needs and why. An attended session asks the person, as above.

Swage's own data root — its database, memory pages and secret store — and the
places in your home that hold keys and credentials (`~/.ssh`, `~/.gnupg`,
cloud and cluster credentials, token files) count as outside the granted
locations even when an attached workspace contains them: the file tools ask
before reading or writing there, and the question says what the place holds. A
sandboxed command does not see them either: they are masked out of its view.
Only an answer naming the private place itself opens it (see [How far an
answer reaches](#how-far-an-answer-reaches)).

A judge is a model that decides such requests, off by default. Choose one
under **Settings → Tools**, as the **Judge model** under **Questions an agent
asks you**, or in the install's `config.toml`; a topic's or an agent's file
does not set it:

```toml
[judge]
model = "claude-haiku"   # a model catalogue key or alias
```

Given the tool, its arguments, the agent's stated justification and the task
the turn is doing, the judge answers yes or no with a reason. In an unattended
session it decides alone, and anything but a clear yes — a no, an unreadable
reply, a judge that could not be reached — refuses. In an attended session a
confident yes or no settles the request, and otherwise the person is asked. A
file call a Python program makes never goes to the judge: an attended session
asks the person, and an unattended one refuses it. A yes lets that one request
through and adds nothing to the session's grants. Every judgement is recorded
as a `request_judged` audit event with the tool, the arguments, the
justification, the verdict and the reason. Under `sandbox.network = "proxy"`
the same judge decides a host the listed hosts do not cover. The judge's
instruction is the `prompts.request_judge` experiment location.

## Context configuration

The `[context]` section of the configuration file controls how the gateway
assembles and compacts conversation context. Every key cascades through the
file hierarchy (Global → Topic → Agent), so a topic-level file can override
the global setting, and an agent-level file can override the topic's.

| Key | Default | Purpose |
|---|---|---|
| `assembly` | `"default"` | Which named context assembly to use |
| `alternatives` | `[]` | Hidden alternative assemblies available for local selection |
| `timeout` | `5` (seconds, at least 1) | How long assembly may take before timing out |
| `budget` | unset | Token budget for the assembled context; must be positive when set |
| `compaction_threshold` | unset (100 messages) | When to compact — `{ messages = N }` or `{ tokens = N }` |
| `diagnosis_reader_model` | unset (session's model) | Model for the diagnosis readers during wall succession |
| `diagnosis_synthesis_model` | unset (session's model) | Model for the diagnosis synthesis during wall succession |

**Settings → Tools** has the assembly, its timeout and the budget, under
**What a turn is given**; the rest are set in a `config.toml`. A
`compaction_threshold` whose count is not above zero is refused. A diagnosis
model that names no model or alias is reported when a diagnosis runs.

## Voice configuration

Speech transcription and synthesis are optional capabilities that use one
provider's OpenAI-protocol audio endpoints — they never route through the
chat model, and changing the default model does not move them.

The `[voice]` section names the provider and the models requested:

```toml
[voice]
provider = "openai"                 # optional where one provider can serve voice
transcription_model = "whisper-1"   # sent to /audio/transcriptions
speech_model = "tts-1"              # sent to /audio/speech
```

The last two keys each name a model id the provider serves for that audio
task. Speech also has to be tried once before Swage offers it: choose **Test
speech model** under **Settings → Voice**, which saves the page too. A speech
request that fails takes it away again until one succeeds. When a capability
is unavailable, `GET /api/voice/capabilities` reports it with an
`unavailable_reason` naming what to address (see [Interfaces and tooling —
Voice capabilities](interfaces-and-tooling.md#voice-capabilities)).

The provider and both ids can be edited in the web UI under
**Settings → Voice**, which also states the prerequisite (a provider with
OpenAI's audio API plus the two model ids). A save applies without restarting the gateway.

## Experimentation controls

Swage can select alternative implementations per session, such as a
different context assembly or working-norms text. The `[experimentation]`
section of `config.toml` governs the selection.

### Selection lifetime

On first use, the gateway selects and records the session's variant for that
location. Experimentation is on as shipped, and each variant registered at a
location is equally likely, the default among them, unless one is forced.
`context.opening` and `browser.snapshot_priority` serve their default until
the configuration has an entry for them. It reuses the recorded choice on
later turns. If the record cannot be read or written, the default serves.
Configuration changes — the global switch, a location's `enabled` flag, a
`forced_variant` — bind only for sessions that reach the location after the
change; a session that already recorded a selection keeps serving it.

### When changes take effect

The web UI's Settings page does not expose experimentation controls, so
changes are made by editing `config.toml`. Restart the gateway to apply
them:

- **CLI / systemd:** run `swage gateway restart`.
- **Desktop app:** quit and reopen the app.
- **Standalone process:** stop and start the process.

Only the global layer needs the restart: its `config.toml` and `instructions/`
are read when the gateway starts, and each turn takes the running
configuration's instructions as given. A save in Settings writes and applies
only the settings you changed; your other edits to the file still wait for the
restart. A topic's or agent's `config.toml` and `instructions/` are read at
each turn and overlaid on the running configuration, so an edit there applies
to the next turn under that scope, in every session alike, with no restart.

### Disabling experimentation

A global switch turns all variant selection off:

```toml
[experimentation]
enabled = false
```

When disabled, every location uses its default variant for sessions that
have not already recorded a selection, and the decision is recorded as such. Experimentation is on by default. Set in the install's
`config.toml`, it needs a gateway restart; set in a topic's or an agent's
`config.toml`, it applies from the next turn under that scope.

### Per-location controls

Each experiment location — identified by a stable string such as
`context.assembly` or `context.working_norms` — can be individually
controlled:

```toml
[experimentation.locations."context.working_norms"]
enabled = true
forced_variant = "family-fallback"
```

- **`enabled`** — defaults to `true`. Set to `false` to disable variant
  selection for this location only; the default variant serves.
- **`forced_variant`** — pins the location to a specific named variant for
  every session that reaches it after the change. The variant must be one the
  location has. A wrong name does not stop the gateway starting: for most
  locations, the turn that first reaches it fails and names the variants there
  are. Remove the key to return to random selection.

See [When changes take effect](#when-changes-take-effect) for when a change to
either key applies.

The shipped locations:

| Location | What it changes | Variants, the default first |
|---|---|---|
| `context.assembly` | How a turn's context is put together | The assembly `[context] assembly` names, then those in `[context] alternatives`: see [Alternatives](#alternatives) |
| `context.working_norms` | The working-norms text a model is given | `authored-v1`, `family-fallback` |
| `context.opening` | Whether a conversation goes on [opening as it was first sent](#what-a-conversation-opens-with) | `kept-as-first-sent`, and `built-each-turn` once the location has an entry of its own |
| `context.material_quoting` | How much reference material a turn quotes whole | `short-whole-v1` |
| `task.prompt` | The prompt of a task definition, in a session that runs one | `definition` |
| `prompts.memory_curator` | The memory curator's instructions | `default` |
| `prompts.succession_summary` | The instruction a conversation summary is written under, chosen when a session first needs one | `default` |
| `prompts.request_judge` | The request judge's instruction | `default`, `reach-tiers` |
| `prompts.model_check` | What a model is told in the requests that [find out what it does](interfaces-and-tooling.md#what-swage-finds-out-by-asking-a-model), chosen for each check | `authored` |
| `prompts.delivered_material_frame` | The frame around material another conversation wrote, such as a delegated agent's result | `authored` |
| `turn.closing_account_request` | The request for a final account when the model's last round after tool rounds returns none | `authored` |
| `turn.reasoning_replay_default` | How far earlier reasoning is sent back to a model with no [Earlier reasoning](interfaces-and-tooling.md#earlier-reasoning) setting of its own | `provider_default` |
| `turn.short_replies_default` | Whether a model with no [Short replies](interfaces-and-tooling.md#short-replies) setting of its own is asked for short replies | `model_default` |
| `turn.recent_result_images` | How many of the newest [images in tool results](interfaces-and-tooling.md#images-in-tool-results) a model that reads images is sent as images, where `[tools] recent_result_images` is unset | `authored`, which sends three |
| `browser.snapshot_priority` | What a browser snapshot too large for its limit keeps | `page-outline`, and `interactive` once the location has an entry of its own |

A location with one variant always serves it, and forcing any other name is
refused.

Installed plugins add their own locations, named by what they share:
`slot.<slot>`, `tools.<name>`, `providers.<name>`, `reply_controls.<name>`,
`web_actions.<name>`, `hooks.<point>.<function>` and `provider_wrappers.<name>` (see
[plugins](interfaces-and-tooling.md#plugins)). Their variants are the names of
the plugins that share the function and, for a slot, the filler the turn graph
names. A web action also has the built-in choice `built_in`, which serves
when the location is absent. The same `enabled` and
`forced_variant` keys control them.

The request judge is configured at install scope. Set
`prompts.request_judge` in the install's experimentation settings. Topic
and agent settings do not affect this location.

### Alternatives

What can be forced or drawn at a location depends on the alternatives
registered there. For `context.assembly`, alternatives are operator-authored:
each is a `<name>.js` file placed in an `assemblies/` directory under the
config hierarchy (global, topic, or agent — the most specific wins). The name
takes lower-case letters, digits and hyphens. List a new assembly in
`[context] alternatives` so the selection loop includes it:

```toml
[context]
assembly = "default"
alternatives = ["my-variant"]
```

The assembly script runs in a caged V8 isolate (no IO, no network, no
timers, no clock) and composes the turn's context from the elements the gateway built.
The script receives four globals:

- `elements` — the turn's context elements, read-only:
  `[{ name, priority, source, tokenCount, messages }]` where `messages` is
  `[{ role, text }]`. Briefing elements expose `render()`, which returns a
  copy with each `{{name}}` placeholder replaced by its current session
  value. A missing value appears as `⟦unset:name⟧`. Use
  `add(briefing.render())` to include the rendered briefing. Adding the
  original briefing keeps its literal placeholders.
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

The elements a script can `add()` or `omit()` are `orientation`,
`working_norms`, `memory`, `materials` (where the conversation has reference
material), `prompts`, `skills` and `history`, one for each briefing, named
after its file `elements/<name>.md`, and `succession` once a conversation has
been compacted. One it leaves out without `omit()` is put back, with a warning
in the turn's report.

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

`browser.snapshot_priority` draws between its two variants only once the
location has an entry of its own under `[experimentation.locations]`; without
one, every session uses `page-outline`, which keeps a page's headings and
navigation longest when a snapshot is cut down. `interactive` gives them no
special place: sections holding links or controls are kept longest, and
headings or navigation without any are cut like prose. A session's choice is
made the first time one of its snapshots from a page with an accessibility tree
is too large for its limit; a page read as a flat list draws none.

`context.opening` works the same way: without an entry of its own, every
session keeps what it was first sent. `built-each-turn` sends each turn the
instructions and tools as they now stand, in place of the ones sent before,
so a provider reads the whole conversation again whenever one of them changes.

### Where selections are shown

**Activity → Record → Variants chosen** lists recorded selections with the
location, variant, reason, session and turn that made the selection. Later
turns add no further event. A missing event for a particular turn does not
identify a recording failure.

### Cascading

Experimentation settings cascade through the file hierarchy (Global → Topic
→ Agent). Per-location entries merge by location id across layers, so a topic
file can force a variant the global file leaves to random selection.

## What a conversation opens with

Every request sends the tools' definitions and the instructions ahead of the
conversation: the session's place and skills, the working norms, your
prompts and guidance. A provider that keeps a prompt cache charges less, and
answers sooner, for as much of a request as repeats the one before. So a
conversation goes on opening with exactly what its first turn sent.

When something it was sent has changed by a later turn, such as a guidance
file, the session's folder or the list of skills, the model is told what the
changed part says now, once, after the message that turn was sent. Later
requests repeat that note where it stands. A tool the session may no longer
use stays in the list, the model is told it is not to be called, and a call
to it is refused.

What you take away from the agent is not kept. A note asking the model to
set something aside would send it again, so the conversation opens afresh,
once, and later requests hold neither the text nor any note that told of it.
That happens when:

- you take away your trust in a folder, detach it or point the topic at
  another place for it. Its path and its `AGENTS.md` are out of the next
  request;
- you archive or remove reference material the conversation was shown;
- something it was sent, or a note since, holds a value you have stored as a
  secret. While the file itself still holds the value, the model reads it
  there and the conversation opens afresh at every turn, so take the value
  out of the file too.

What was said in the conversation stays in it: a file the agent read, or a
token you typed in a message, is part of what happened. A program such as
Codex that keeps the conversation itself starts another, and is handed this
one as it now stands.

A conversation also opens afresh when:

- another model, or another provider, answers it;
- a tool is added, or its definition changes;
- a [summary](#succession-compaction) takes the place of its earlier messages,
  or a token budget cuts a message that told of a change;
- an assembly or a plugin leaves out other parts of the context than it did;
- the record of what was sent cannot be read, or cannot be checked for stored
  secrets.

A part an assembly leaves out is never sent, and neither is news of a change
to it.

Memory is the exception. It is read again for every turn, as is any part of
the context a plugin or an assembly builds for the turn.

A skill an agent loads during a conversation stays where it was loaded, whole,
until a summary takes that part's place. Loading it again while its
instructions are still there answers only that it is active and where they
are. Once you switch the skill off, the model is told that it no longer
applies, and is told so again where the conversation opens afresh or is cut
short with the skill's instructions still in it.

The [turn context inspector](interfaces-and-tooling.md#turn-context-inspector)
says whether a turn kept an earlier opening, or why it sent a fresh one, and
what it told the model had changed.

## Succession compaction

When the turn's assembled message list exceeds the compaction threshold
(default: 100 messages), the turn runs on a **successor** — a fresh context where the
older part of the conversation history is replaced by a summary, the newer
part is kept verbatim, and every other context element (orientation, norms,
prompts, briefings, skills) is rendered afresh from its sources. The
conversation goes on [opening](#what-a-conversation-opens-with) with those
from then on. The summary
is written against the carried elements, so it records what the conversation
established rather than restating what the context already says.

Wherever Swage cuts a conversation down to fit, it keeps history that
opens on a user message rather than on the model's own turn or a tool
result, and keeps a tool-using exchange from the request that began it,
wherever the history holds a user message to open on. Each cut gets there
its own way, and each says below what it does where it cannot:

- **Succession**, splitting summary from kept history, moves the split forward
  to the next message a person wrote, or back to the nearest earlier one where
  there is none after it. Delivered material in the user's place, such as a
  delegated agent's result, and platform notices do not count. It aims to
  summarise the older half of the messages. With no such message, the turn has
  no successor.
- **A context `budget`** too small for the whole history drops whole old
  rounds, oldest first, until what is left fits and opens on a user message,
  or until no droppable round is left. System messages and the latest exchange
  are never dropped, so a context whose latest exchange alone exceeds the
  budget stays over it. This is the default assembly's doing: what a script
  composes is sent as it stands, with a warning in the report where it is over
  the budget.
- **The agent's own truncation** runs where there is no successor or it is
  still too large, and once no summary brings the conversation within the
  limit. It keeps the most recent rounds and, where they do not open on a user
  message, puts the request they answer back in front of them, so the opening
  request is kept while the rounds between are dropped. A message a summary
  kept is kept only where the cut also has room for the turn's own latest
  request; otherwise the latest request is kept. A cut never leaves the system
  messages alone, and in a conversation where every user message is delivered
  material, such as a delegated agent's result, the cut opens on one of those
  messages: where it does not already start on one, it reaches back to the
  latest one before it. If the conversation is still too large after that, the
  turn fails and says so.

### Wall-triggered succession

When a session's calls or turns keep failing, Swage has models work out what
went wrong and carries the session on from their account in place of the older
messages, however small the context still is. Such a repeated failure is
called a wall. Swage finds one in the six most recent completed, incomplete,
failed or interrupted turns when there are:

- three failures of the identical tool call (same tool, same arguments)
  anywhere in that window, or
- at least five failed tool calls and failed turns combined.

Where both hold, the repeated call is the one reported.

The older history is then read once. Separate
readers each report on part of it: what that part established and where the
work went wrong. The readers share the history by size, so a few large tool
results do not leave one reader with nearly all of it. Two writers then work
from the readers' reports, side by side and without the messages: one writes
the notes on what the conversation established, under the session's summary
instructions, and the other a synthesis of what went wrong. The session goes
on with the notes, so work unrelated to the walls is kept, followed by the
synthesis.

- A turn whose walls match the set the previous diagnosis answered carries
  the same notes and synthesis again over the same split, without any model
  call; the messages since that split are kept as they were.
- Once the checks find no wall, the turn uses full history unless the
  ordinary compaction threshold is exceeded.

The diagnosis models are selected by model catalogue entry or alias, resolved
the same way as ordinary turns resolve a model. `diagnosis_reader_model` names
the readers' and `diagnosis_synthesis_model` the one that writes what went
wrong, both under `[context]`; each left unset is the session's own model. The
notes on what the conversation established are always written by the session's
own model.

If a reader fails, or its report is empty or cut short, or the synthesis or
the notes cannot be written, the turn falls back to threshold-only compaction — it compacts only when the
context exceeds the threshold — and the failed attempt is retained in the
context record.

Transient provider failures (rate limits, timeouts, HTTP 5xx responses,
malformed streams, and connection errors) do not trigger wall succession.
A refused turn also leaves the window unchanged.
