---
description: How Swage defines agents (including conversational authoring and the API), reads operator guidance from AGENTS.md, resolves tool permissions, enforces approval, isolates tool execution, handles delegated grant inheritance, resolves effort per model, configures context assembly and compaction, controls experimentation and variant selection, carries on a session whose calls keep failing, and configures voice transcription and synthesis
---

# Agents and permissions

What an agent is, what it may do, and what it asks you first. Use this page to
create and configure agents, set their permissions, and understand the sandbox
their commands run in.

For a first session, [choose how agents run](../README.md#choose-how-agents-run)
before you set up individual agents.

- **Setting up agents:** [definitions](#agent-definitions), [changing the
  configuration from a conversation](#configuration-in-conversation),
  [reasoning effort](#effort), [standing instructions in
  `AGENTS.md`](#operator-guidance-agentsmd), [web
  search](#search-configuration).
- **Deciding what they may do:** [permission presets](#permission-presets),
  [tool permissions](#tool-permission-model), [what waits for your
  yes](#what-waits-for-your-yes), [limits on delegated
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
- **Tool permissions** can narrow the tools an agent starts with. A
  wildcard allow list defers to the other list. Otherwise Swage expands
  each list's bundles and keeps the tools both lists then name.
  For example, `browsing` on one list and `browser_navigate` on the
  other keep `browser_navigate`, since the `browsing` bundle holds it.
  Denies from either side stand. The agent can still [name other
  tools](#what-happens-when-an-agent-restricts-its-allow-list).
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

> Create a global agent called Researcher, id researcher, to find information
> in files and on the web. Start it with file_read, url_fetch and web_search.

To edit it, ask “Change Researcher's instructions to cite the file path or
web address for each finding, keeping its other settings.”

The starting tools don't make an agent read-only. It may get other tools,
including ones that write, without asking. [Deny a
tool](#what-happens-when-an-agent-restricts-its-allow-list) to keep it out
of reach, or use **Ask me before it changes anything** to review each change.

The agent can list definitions to find the id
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
though the definition can be recreated. The conversations a deleted agent
leaves behind take up an agent made again with its id, so where making it
changes the tools they have, Swage asks you first, or tells you under **No
limits**. The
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
does not start with](#tools-it-does-not-start-with). Its name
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

The `deny` list above withholds only the tools and bundles it names — it is an
example blocklist, not a guarantee that the agent stays read-only. Other tools
that write or act (such as `plugin_package`, `plugin_settings`,
`workflow_save`, `workflow_run`, `conversation`, `secret`, `task_definition`,
the `knowledge-curation` and `knowledge-citation` bundles, and any tools
plugins add later) stay in reach unless you deny them too.

Getting a tool by name is separate from permission to make the call. `allow`
sets only the tools the agent starts with: under **Only what you gave it**
with questions enabled, Swage asks before the agent gets a non-denied tool
outside `allow`; under **Gets what it needs**, **No limits, but asks about the
short list**, **No limits** or [skipping questions](#skipping-questions), the
agent gets any non-denied tool by name without asking (unless that tool is on
**What waits for your yes**, which still waits under **Gets what it needs**
and **No limits, but asks about the short list**). The `workflow` and
`workflow_question` grants always need naming in the rules. Once the agent
has the tool, making the call still waits when the tool is on **What waits for
your yes** or `require_approval` (in any session that reviews calls), or — for a
call that changes or acts, rather than a read-only observation such as
`file_read` — whenever **Ask me before it changes anything** is on. **No
limits** and skipping questions pass over **What waits for your yes** and
`require_approval`, while `deny` and **Ask me before it changes anything**
(for calls that change or act) still hold under every preset. To keep an agent read-only as tools are added, run it under **Only
what you gave it** with questions enabled and/or turn on **Ask me before it
changes anything**, alongside any specific `deny` rules you want enforced
everywhere.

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

An agent with the default grants has all the tools below. Swage asks you
before the agent changes how freely agents run or [what waits for your
yes](#what-waits-for-your-yes) unless you have chosen **No limits** or
[skipped questions](#skipping-questions). **Ask me before it changes
anything** still applies with either choice.

| Tool | What it reads or changes |
|---|---|
| `agent_definition` | List agents and choose or clear who starts new conversations. The `agent_definition` permission covers the installation and this conversation’s topic, including editing definitions. The `topic` permission allows listing and choosing for any topic and the installation, without editing definitions. |
| `model_provider` | The configured providers, their model catalogue, the default model and the Light work model. It can select the default model, choose or clear the Light work model, set or clear a model's default reasoning effort, control how far earlier reasoning is sent back on providers that support it, set or clear whether a model takes supplied reasoning and whether its provider drops earlier reasoning, set or clear whether a change of effort loses the provider's prompt cache, and set or clear whether a model reads images, whether it takes tools, whether it can make several tool calls in one reply, and which reasoning control it has. For each value in force it says where it comes from: the model's own setting, the provider's settings, the provider's model listing, what Swage found by asking the model, or the protocol's default. It says so where asking the model settled nothing. It refuses replay changes for Codex, Antigravity, Claude subscription and plugin providers, and a new or changed default effort that no request to the model would carry. |
| `topic` | The topics, as the sidebar and a topic's settings page show them. It can create, rename, describe, tag and delete a topic, attach a folder to it, detach one, trust or stop trusting one and relink one that has moved, list the folders on the gateway's machine to find one to attach, and choose the saved surfaces each new session in the topic opens with. The same permission allows choosing a starting agent through `agent_definition`. A topic's security checks are read and changed with `security_settings`, not here. An agent cannot delete the topic its own conversation is in. Nobody can delete a topic that holds orientation cards, citations or curation assertions: Swage says which it holds, and what is running there goes on. |
| `security_settings` | The installation or topic security settings, including the preset for new sessions, the sandbox and the list of what waits for your yes. It can change those settings and clear overrides so they inherit again, and a session that asks about limits asks about each change. It reads the permission preset of the session it runs in; `conversation` changes that. The gateway token check is installation-wide. |
| `settings` | The installation's settings as the Settings pages show them: providers and their models, the default model, generation presets, the speech models, the settings for tools, memory, context and sessions, such as web search, the shell's time limit and when a session is archived, the plugins that stand around every provider call, and how your browsers draw Swage under Appearance and Accessibility. It can change any of them by naming only what it changes, add or remove a provider or a preset, ask a model a few small questions to find out what it can do, and restart the gateway where Settings offers to. [What `settings` leaves to you](#what-settings-leaves-to-you) gives its limits. A change to which tools agents are allowed or are asked about, to how long questions wait or to whether Claude Code may run turns on whatever it is set up with follows the same rules as a change to security settings. A change to the default model, to the voice, or to what the model that answers you depends on is undone unless you [say to keep it](#changes-that-go-back-unless-you-keep-them). |
| `skill` | The skills agents can load, each with whether it is switched on. It can switch a skill on or off for every topic. |
| `channel` | The messaging services an agent can be reached through, the chats already linked, and which link codes are not yet used and where each leads, without the codes themselves. It can issue a link code for Telegram, which sends the linked chat's replies back to that chat and nowhere else. In a session that reviews actions you are asked before it issues one, because a code lets a messaging account talk to an agent as you do. |
| `turn_graph` | The turn graph and its revisions, as Settings → Turn graph shows them. It can propose a revision and put an earlier one back into service; either is refused where the graph has changed since the agent read it. In a session that reviews actions you are asked before either, because a revision can remove a plugin's veto or replace the step that judges a request a session's grants do not cover. |

Some of these changes widen what later work can reach, so a session that
reviews actions asks you before each, even in a sandboxed turn: attaching,
trusting or relinking a folder, choosing the starting agent, listing the
machine's folders, and changing which plugins stand around provider calls,
whose code runs outside the sandbox. A remembered answer can cover this
review. If you ask before each change, you still have to approve the call.
A turn nobody attends (a helper's, a
schedule's, or one started from a linked chat) [leaves the question with
you](#a-question-that-waits) and goes on without the change.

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
- sign a provider in or out, such as Codex;
- choose or clear a program the gateway runs on its own machine, such as the
  Python interpreter or the browser. You set these in `config.toml`;
- change the sites the browser opens without asking, which `security_settings`
  changes;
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
removes it. It switches a conversation, its own included, to another
[permission preset](#permission-presets), following the rules for changing
limits. It changes no conversation's agent and sends no message. An agent
cannot stop or delete the conversation it is running in. It can also search
every conversation, archived ones and branches included, by what was said in
it or what a tool returned, and open one at the message found.

A short conversation is read whole. A longer one opens with its summary, where
[compaction](#succession-compaction) has written one, and a list
of its messages. The agent then searches it, or reads a message or a tool's
result at a time.

Two tools let an agent act in your place in another conversation or in a
workflow run, where what it does runs with that conversation's or run's agent
and tools rather than its own. Each change is asked about first in the
sessions that [the changes above](#configuration-in-conversation) are.

- `conversation_turn` sends a message to another conversation. With
  `conversation`'s branching it does there what **Edit message**, **Ask
  again** and **Try again** do in the web UI. It also runs a control a plugin
  offers on a reply. The turn it starts counts as unattended: it [leaves its
  questions with you](#a-question-that-waits) and goes on without the answers.
  It runs within the conversation's limits and [the agent's
  own](#work-an-agent-hands-on), whichever allow less.
- The `workflow_question` grant lets `workflow_control` answer a question a workflow run is waiting on, in any
  topic: a [decision hold](workflow-engine.md#decision-holds), with one of its
  verdicts, or an event the script is waiting for. An agent refused because
  the work it is doing came from that run can answer once that turn is over.
  For reading those questions across topics with `workflow_inspect`, grant
  `workflow` too.

Neither changes anything in the agent's own work: the conversation it is
running in, one that started it, one it started, one started by the same
work, or a workflow run any of those started. The agent can still read the turns
and controls there. A conversation the agent opened with
`conversation` is its own work too, so it cannot answer that conversation's
workflow runs, though it can send messages there. A run
also counts as the agent's own when a reply control the agent ran in
another conversation started it, or when it began in a turn that the
agent's message or reply control started there, or that a schedule the
agent made, changed, resumed or ran started there. This is
recorded as the run starts, so deleting the conversation or schedule on
the way does not change it. Where the record is missing, no agent can
answer. Everything they do is recorded as the agent's, not yours, in the
record of the conversation acted in. The record of an answer to a workflow
run is kept even when the conversation it came from is deleted.

`pending_question` lists the questions waiting on you, as Activity shows
them, so an agent can tell you what is waiting. It can refuse one where you
tell it to. No agent can allow one: only you can.

`surface_read` lists this conversation's surfaces and opens one by title or
id. `surface_write` creates and changes them, adds and resolves notes and
saves a fresh copy to the Library. `surface_library` lists saved surfaces
and adds a copy to this conversation. The `surfaces-read` bundle includes
that last ability as well as `surface_read`.

The separate `surface` permission extends all three tools to other
conversations. It also lets the agent read resolved notes, edit or remove
notes, restore a removed module or note, read the content of a saved entry
and change or delete the entry. Changes are recorded as the agent's.
Questions about this wider permission still cover one operation at a time.

The workflow tools keep the permissions of each part. You can give
`workflow_run` to start runs and any of these separately.

| Tool | What a rule gives |
|---|---|
| `workflow_scripts` | `workflow_list` lists available workflows and `workflow_save` saves and updates scripts in this topic. |
| `workflow_inspect` | `workflow_run_status` shows runs and questions in this topic and acknowledges endings. `workflow_run_account` shows how a run ended. |
| `workflow_control` | `workflow_hold` lists and answers holds and `run_event_post` sends events and answers questions asked by event. Both act as the agent in this topic. |

A rule naming a tool in the left column gives both parts in its row. The
list of holds appears in `workflow_inspect` for an agent with `workflow_hold`.
Giving inspection alone lets the agent look without answering.

Two grants must be named separately. `workflow` lets an agent list and
read scripts and runs across topics, stop a run or resume an interrupted
one. A Stop is recorded as that agent's, in its conversation.
`workflow_question` lets it answer in your place as described above.

A graph proposed with `turn_graph` that passes its checks serves at once,
for every session; one that fails is recorded with the reason, and the
revision before it goes on serving. No revision is edited or removed. See [The turn graph](interfaces-and-tooling.md#the-turn-graph).

`plugin_settings` lists, reads and saves the settings sections installed
plugins declare. For a section that varies by model, it can read or change the
defaults or one model's override. See [Reply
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
plugin it grants to. Installing or enabling a script plugin can run code
outside the sandbox. In a session that reviews calls you are asked about
an install, enablement or secret grant unless an answer already covers it.
An install approval covers the package and the effects shown, including
the controls an upgrade removes. Disabling or removing a plugin or taking
a grant away is reviewed like any other action. See
[Installing from a conversation](interfaces-and-tooling.md#installing-from-a-conversation).

`secret` lists the secrets the gateway keeps, never with their values, and
stores, changes, rotates, revokes, restores, removes and checks them. It
removes only a secret an agent stored. Once a login is stored, which agents may
use it, whether it waits for your yes and how long it is kept are yours to
change, under Settings → Logins. Secrets an agent supplies or generates are owned by
`agent`. New logins go to [your password
store](interfaces-and-tooling.md#your-own-password-store)
if you set one up. No answer gives
the agent a value, one it had generated included, and nobody is shown a value
an agent had generated, so it is used only through the secret: by a plugin
granted it, by a tool given its `secret://` reference, or by a program that
[fetches it by name](interfaces-and-tooling.md#logins-in-programs).
Registering a secret read from the gateway's environment, a file on its host
or a command, or changing where one is read from, stays yours. It can rotate a
managed secret or a login in your own store by giving its new value, so it can put a new key you give it in place.
A secret an agent stored becomes yours once you give it a new value, and any
plugin an agent had granted it to loses the grant. In a
session that reviews actions you are asked before a rotation or a
restoration, which can change whose account a service is used on.

`remembered_answer` lists the answers the installation remembers, as Settings
→ Security shows them, and forgets one, so that what it allowed is asked about
again, unless a wider answer still allows it. A forgotten answer is recorded as forgotten by you or by the agent, in
the conversation it worked in.

`recovery_export` captures a [recovery
export](interfaces-and-tooling.md#recovery-exports) and lists those captured, as
Settings → Recovery does, each by what it counts. An export carries the value of
every secret Swage stores itself, so no agent reads one: you download it from
Settings → Recovery. For a login in your own password store the export
keeps only the reference. A program fetching a login with `swage-login`
doesn't change what the export contains.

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
apply to new turns. Until one is configured, no agent is offered
`web_search`.

## Tool permission model

### Permission presets

Every session runs in one of four ways, narrowest first, and may [ask before
every change](#asking-before-changes) as well. The allow list says which tools
a session starts with. The way it runs decides whether it can have another,
what its tools may reach and what you are asked about. A tool you deny stays
denied however it runs. The name in brackets is the value `permission_preset`
takes in a configuration file.

- **Only what you gave it** (`workspace`, the default). A file tool asks
  before it uses a file outside the folders you gave the agent. A sandboxed command
  can write only in those folders, and can read the rest of the machine
  except private places: keys, stored logins and Swage's own data. The
  browser asks before it opens a site it has not been allowed, including one
  a page redirects to or a form submits to. The page's request proceeds once
  you allow it. If you stop the turn while the question waits, or the
  question runs out of time, the page stays on what it had loaded, and the
  agent's next browser step starts at once. The agent is told what happened
  with the next page a browser step reads back.
- **Gets what it needs** (`takes_what_it_needs`). The agent has its own
  folders and can read the machine except those private places. Any other
  folder, local service or site it gets by naming it, for that run only,
  with nobody asked. It asks you about what [waits for your
  yes](#what-waits-for-your-yes).
- **No limits, but asks about the short list** (`unrestricted_but_asks`). It
  can do anything you can do on the machine, and asks you only about the short
  list of [what waits for your yes](#what-waits-for-your-yes).
- **No limits** (`unrestricted`). It runs as you: it can change anything you
  can, Swage's own files included. It asks nothing. When it uses Swage's own
  tools to change how freely agents run, what waits for your yes, or the tools
  an agent or a task has, Swage tells you afterwards what changed. An edit it
  makes to a file such as `config.toml`, with a file tool or a command, changes
  the same settings and is not told to you. **Activity** shows a change to the
  security settings made that way once Swage has read the file. **Ask me
  before it changes anything** still applies if you tick it.

The short list starts as administrator rights, running anything outside
Swage's limits, and private keys and Swage's own data, and you can put a
folder, a website or a local service of your own on it. The tools you marked to
ask first (`require_approval`) and the logins you marked wait for your yes in
the same way.

[Administrator commands](guides/run-administrator-commands.md) always run
outside the sandbox. The sandbox limits ordinary commands.
Where the sandbox is off, or
this machine cannot run it or cannot refuse a command everything it should,
Swage says so beside each place you choose, and marks the **Permissions**
menu *Not fully in force*. Turning the sandbox off in Security changes only
the sandbox: commands then run unconfined, and nothing more asks than with
it on. If the sandbox [fails to start](#a-machine-that-cannot-sandbox), a
session that reviews calls also reviews calls that could change something.
With the sandbox or without, a session that reviews calls asks
before a call that widens what later work can reach, such as installing a
plugin (see [Configuration in conversation](#configuration-in-conversation)).

You choose how agents run in these places:

- **As Swage is set up.** The first time you open a new install, it asks how
  your agents should run and saves your answer as the install's own setting.
  Skipping the question saves the way offered first. If the question is open
  in two windows, the first answer stands. The other window says so, and shows
  how your agents run. An install that was already in use, or whose `config.toml` names a `permission_preset`, is not
  asked.
- **For the install or a topic**, under **Settings → Security** and in a
  topic's security settings: *How agents run in new sessions*. A topic's
  choice stands over the install's.
- **For a session you are about to start**, from the **Permissions** menu
  beside its topic. The menu shows what the topic gives and follows it if you
  choose another topic, until you pick a way yourself.
- **For a session already open**, from the same menu in its header. The
  session keeps its way of running when a default later changes.

No limits is confirmed before a session has it, as it starts or later. For an
open session the question is shown by the same card as every other question
and to every client the conversation is open in, until you answer it; "don't
ask again" is remembered like any other answer, and covers a session you are
about to start too. Each switch, each refusal, and each start under a way
chosen for that session is recorded in the audit trail. A switch to a way
that allows less stops the turn the conversation is running, and the
conversation says that the change stopped it. After a switch, a browser page
the session left open is held to the new choice: a site it opened under the
old one is decided again, unless the browser's allowed sites or a remembered
answer cover it, or you handed its page back to the agent yourself. A process a plugin kept for the session stops, and starts
under the new choice when it is next needed.

An agent that starts a conversation for you can choose a way of running
no freer than its own.
One you ask to switch a conversation that is already open, its own included,
normally has Swage put the question to you. Under **No limits** or with
[questions skipped](#skipping-questions), it can make the switch without
asking unless you have it ask before changes.

### Sites the browser opens without asking

**Settings → Security** and a topic's security settings list the sites an
agent's browser opens without asking you (`tools.browser.allow_hosts`), one
to a line, including ones on this machine or your own network. An entry is
one whole host, such as `wiki.example.org`, `192.168.1.20` or `[::1]`, with
no scheme, port, path or `*`. A topic's own list stands in place of the
install's. Swage's own address is refused whatever the list says. A listed
site is also open to `url_fetch` and, where the sandbox's network is `proxy`,
to commands. A whole host listed under `sandbox.egress_hosts` opens in the
browser in the same way. A site you also put on the list of [what waits for
your yes](#what-waits-for-your-yes) is asked about first all the same. An
agent you grant `security_settings` can change the list for you.

### Asking before changes

A session that asks before changes puts each call that would change
something to you first: a file edit, a command, a browser action, a changed
setting. Calls that only read run as they would without it. You say yes to one
call at a time, so an answer you gave earlier, or gave for the whole session,
does not cover the next one, and `dangerously_skip_permissions` does not
answer in your place. A turn nobody attends, such as a scheduled one, [leaves
the question with you](#a-question-that-waits) and goes on without the change.

A command you allow under **No limits** runs outside the sandbox. It can
write to the workspace and anywhere else you can write. A sandboxed command
can write to the session's own working folder and the folders you allow by
name with that command. A file tool you allow makes its change where it says.

You can use this with any of the four ways of running. In a conversation,
open the button beside **Permissions**. It shows **?**, **Asks before
changes** or **Not fully in force**. Tick **Ask me before it changes
anything**. In the security settings for the installation or a topic,
choose a specific way under **How agents run in new sessions** to see the
tick box. In a configuration file, put the two choices together.

```toml
permission_preset = "workspace"
ask_before_changes = true
```

A topic that says nothing of its own about how its agents run asks as the
install does. One that sets a `permission_preset` asks only where it says so
itself.

Releases up to 0.4.0 had a **Read-only** preset, which refused changes
without asking. A conversation, topic or install that used it now runs
with **Only what you gave it**, asking before changes. Swage reads
`permission_preset = "read_only"` in a configuration file as those two lines.

### Work an agent hands on

Work an agent hands to another agent, a schedule, a workflow or another
conversation keeps the limits of the agent that handed it on, however freely
the one that does the work runs. An agent under **Only what you gave it** that
delegates to one with **No limits** gets no more done by it than it could have
done itself: the same folders are open, and the same things ask or are refused.
The one that does the work keeps the folder Swage makes for it, and any limits
of its own that are narrower still. So does whatever that one hands on in
turn. Where the conversation works in a folder that the agent handing on the
work was not given to read, the work is done in the folder Swage makes instead.

What you gave the conversation that does the work is for your own work in it,
a website whose [page you handed
back](interfaces-and-tooling.md#using-a-website-yourself) included. Where it was given a tool, a folder, a website or a login that the agent
handing it work was not, it has that thing as the other agent would have had to: with
nobody asked, or by asking you. You are asked
once for a piece of work, and can let your yes stand for the topic or
everywhere. Where the other agent has to ask about a tool on its
`require_approval` list, each call needs that review before it runs,
whether or not anybody attends. The commands of the one that does the work are held
to whichever of the two has less: the sandbox, the network and the local
services they may use.

- **Helpers.** A helper, or a conversation an agent opens, starts as its topic
  says or as the agent runs, whichever allows less. A helper the agent
  continues later is held to the agent's limits as they are then.
- **Messages.** A message an agent sends to another conversation is answered
  within the sender's limits. If that conversation is busy, the message waits
  and is answered on its own afterwards. What you write in the same
  conversation is answered as the conversation itself runs.
- **Schedules.** Every run of a schedule an agent made keeps the limits that
  agent had when it made it, and so does the script a run starts with. If
  another agent changes, resumes or runs it, the narrower of the two holds,
  though the schedule keeps [what you allowed it](#what-a-schedule-is-allowed).
  A check before a run looks at no file that the agent could not have read,
  unless you allowed the schedule to.
  Change what the schedule does yourself and it is yours: its runs have no
  limits but those of the conversation they run in.
- **Workflows.** A workflow an agent saves or starts holds every agent it
  calls the same way, workflows it starts in turn included. One an agent saved
  is held to that agent's limits even when you start it, until you save a
  change to it yourself.

A schedule or saved workflow keeps what the agent had without asking you.
Each time it starts, Swage checks which of your remembered answers still
apply there. Allowing something once or handing the agent a web page gives
no permission to future runs.

Tighten the way a conversation runs and whatever its agent handed on is held
to that too, from the next turn, helper or scheduled run to start. A change
that stops the conversation's turn stops the helpers that turn started too. **Forget**
also takes an answer away from future runs. Any other run already under way, even
one waiting to resume, keeps the limits it began with, but it can ask you again
for something it had only by the answer you took back. To end it sooner, stop it. Loosening
the way a conversation runs, and a folder you attach later, does not reach work
already handed on. A yes you give later does, where it is for that work, its
agent, its topic or every agent.

Switch a helper's own conversation yourself, from its **Permissions** menu,
and it runs as you chose, whatever started it runs under. What you denied the
agent that started it stays denied for that agent's work. Another agent that
sends work there still has it done within its own limits.

### Skipping questions

To skip ordinary tool, location and site questions, put this at the top of
`config.toml`, above the first table.

```toml
dangerously_skip_permissions = true
```

In the install's `config.toml` it covers every session, once the gateway has
restarted. In a topic's or an agent's `config.toml` it covers the sessions
there, from their next turn. A topic cannot turn it off while the install has
it on. Settings has no control for it, but **Settings → Security** says
**Questions: skipped** where it is on.

What you ruled out still holds: a tool you deny stays denied. An agent can
have other tools by calling them. The `workflow` and `workflow_question`
grants still need naming and acting in your place on a workflow run
still waits for your yes each time. A session that
asks before changes still asks. A change an agent makes to a model or a voice
then stays without your saying so.

### Default grants

A fresh configuration uses `allow: ["*"]`. This includes the workflow tools
with their ordinary permissions. Access across topics, reading a script’s
source, stopping and resuming runs, and answering in your place are
[granted separately](#tools-outside-the-bundle). The deny list
and the list of tools to ask about start empty. The session's other
checks still apply. A tool on the `require_approval` list waits for your yes,
even if the agent gets it by naming it during the run. **No limits** and
[skipping questions](#skipping-questions) bypass this list.

An attended session pauses for your answer. Work nobody attends, such as a
schedule's run, [leaves the question with you](#a-question-that-waits) and
goes on without the call. A Python program's own calls through the `swage`
module meet the same review. Each call that needs one asks its own
question, apart from the answer given for the `python_execute` call.
A [schedule's script](interfaces-and-tooling.md#scripts-in-schedules)
that needs approval for `shell` runs only where you have
[allowed the schedule](#what-a-schedule-is-allowed) to use that tool.
A `require_approval` list in a global, topic or agent config file replaces
the inherited list. An agent definition's permission overlay narrows
grants only; an explicit `require_approval` field is refused before saving.

### What waits for your yes

The short list says what an agent needs your permission for. **No limits**
and [skipping questions](#skipping-questions) pass over the whole list.
These are the initial entries.

- administrator rights, which include the sockets of Docker, Podman, containerd
  and CRI-O that give them;
- private keys, stored logins and Swage's own stored data;
- running something outside Swage's limits;
- a change to how freely an agent runs, to the tools that an agent or a task
  you already have may use, or to this list. This entry stays on the list.

Change the list under **Settings → Security → What waits for your yes**,
for the installation or for one topic. You can also ask an agent to change
it. Where the list applies, Swage asks you before making the change.

> [!WARNING]
> Under **Gets what it needs** and **No limits, but asks about the short
> list**, removing **Run commands as an administrator** lets an agent run
> [administrator commands](guides/run-administrator-commands.md) without
> asking you. Keeping **Run something outside Swage's limits**, private
> places or individual folders and sites on the list won’t confine those
> commands. A login marked to ask first, a separate tool review or **Ask me
> before it changes anything** can still require your approval.

In `config.toml` it is `waits_for_yes`, a list of names:

```toml
waits_for_yes = ["administrator", "unconfined", "private"]
```

You can also put a folder, a website or a service on this machine on it. Its
name is what it is, a colon and which one: `folder:/home/you/accounts`,
`site:bank.example.org` or `service:/run/example.sock`. A folder is listed with
everything inside it. Give a website's host without a port. It covers all
ports, including when another address redirects there, and the same host
written another way, such as with a dot at its end. The list applies to
the browser, page fetches and commands using Swage's network proxy. Only
you can allow a listed site there, even if another setting allows it or
a [judging plugin](#requests-beyond-the-grants) would approve it. **With open networking or without a sandbox,
commands can reach listed sites without asking.**

Where the list applies, each entry takes effect immediately, including
for work already underway and access you previously allowed. A yes you give after that
opens it as far as you say. To be asked about a tool, put it in
`require_approval`, which can also set how long its question waits. That too
holds from then on. Codex cannot be made to ask halfway through a turn, so
where it could run commands or change files unasked, its turn is stopped and
the next one asks. Codex normally cannot see a listed folder of services, even a service
you allowed inside it. There is an exception if Codex can write in that
folder or a folder below it. With network access, it can reach a service
that starts in the writable area during the turn. Keep service folders
outside the places Codex can write if you rely on that restriction.

A Docker or Podman socket you add to **Local sockets** yourself is allowed
by that, and is not asked about again unless you name that socket on the list.

Whether a login waits is kept with the login, under **Settings → Logins**: an
agent then asks each time it would enter it, on its own site too, until you
say yes for longer than the one time. Under **Only what you gave it** it asks
before it enters a login that does not name it, too. Any other is entered on the
site you stored it for.

A session whose own folder is on the list still starts. It works in its
scratch folder instead, and the agent asks you when it needs the listed one.
What you put on one topic's list leaves the other topics' schedules with what
you allowed them.

A folder an agent has never opens a private place inside it, whether or not
`private` is on the list. Taking `private` off the list lets an agent running
under **Gets what it needs** or **No limits, but asks about the short list**
open one by name. **Only what you gave it** still asks.

### Finding a tool in Settings

**Tool allow rules**, **Tool deny rules** and each bundle under **Tool
bundles** are lists you add to from the tools this installation has: Swage's
own appear together under **Built in**, followed by tools from active
plugins. Type in the field under a list to find a tool by its name or by what
it does, and each tool says what it does beside its name. The arrow keys move
through the matches and Enter takes the one marked.

A list also takes what no tool is called. Type it and choose the entry that
adds it as typed, or leave the field. Both lists take bundle names.
In **Tool allow rules**, `*` includes every tool, even those that change
settings or act on your behalf. Two workflow permissions still need naming,
`workflow` and `workflow_question`. **Tool deny rules** take patterns such as
`browser_*` and take precedence over `*`. An entry that names no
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
way: the context assembly, the voice provider and its two
models, and the schemes an image reference may arrive under. Each takes a name
its list does not hold, except that a context assembly nobody has written is
refused. Text typed into one of these fields is taken when you press Enter or
leave the field.

### Tools it does not start with

**Settings → Agents** shows which tools an agent's definition names but
doesn't give it at the start of a turn. The agent can still ask for a tool
by name or use it without asking, depending on the [permission
preset](#permission-presets). A denied tool stays denied.

| Why the agent starts without it | How to include it from the start |
|---|---|
| The installation's allow list omits it | Name it in **Tool allow rules** under **Settings → Tools** |
| **Tool deny rules** withhold it | Change the rule under **Settings → Tools**, which may be a pattern that matches the name |
| The topic's or agent's `config.toml` omits or denies it | Check the allow and deny rules under `[tools]` in that file |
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
2. **Starting tools.** A tool in `allow`, directly, through a bundle or
   through `*`, is available from the start. For other tools, the
   [permission preset](#permission-presets) decides what the agent can
   have by naming it and what needs your permission.
3. **Approval.** Where the session asks about a tool or the call needs
   something that [waits for your yes](#what-waits-for-your-yes), the call waits for permission. Work
   nobody attends leaves the question with you.
4. **Allowed.** The call proceeds.

An approval rule tells Swage when to ask. It never overrides a denial.

### What happens when an agent restricts its allow list

With the default installation rule `*`, an agent with
`allow: ["knowledge_search", "knowledge_orient"]` starts with just
`knowledge_search`, with both evidence and cards available. With `allow: []` it starts with none. Getting another tool by name
is separate from permission to make the call. Under **Only what you gave it**
with questions enabled, Swage asks before the agent gets a non-denied tool
outside `allow`. Under **Gets what it needs**, **No limits, but asks about the
short list**, **No limits** or [skipping questions](#skipping-questions), the
agent gets any non-denied tool by name without asking (unless that tool is on
**What waits for your yes**, which still waits under **Gets what it needs**
and **No limits, but asks about the short list**). The `workflow` and
`workflow_question` grants always need naming in the rules. Once the agent
has the tool, making the call still waits if the tool is on **What waits for your
your yes** or `require_approval` and the session reviews calls, or — for a call
that changes or acts, rather than a read-only observation such as `file_read`
— whenever **Ask me before it changes anything** is on. **No limits** and
skipping questions pass over **What waits for your yes** and
`require_approval`, while `deny` and **Ask me before it changes anything**
(for calls that change or act) still hold under every preset.

To keep a specific tool or bundle from an agent however it runs, add it to the
agent's `deny` list (or **Settings → Tools → Tool deny rules** for all
agents). Because new tools and plugins can be added later, a `deny` list
withholds only what it names; use **Only what you gave it** with questions
enabled and/or **Ask me before it changes anything** when you want every
unlisted write or action to wait.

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

When a worker names a tool, Swage checks both the worker's and the
sender's `require_approval` lists, even if the tool was missing from one
or both starting lists. A denial on either side still rules the tool out.

The worker keeps its own timers. For a tool only the sender marked for
review, the worker's default timeout and timeout policy apply. A worker
nobody attends leaves its question with you in the conversation that
started it.

### Audit record

After applying all bounds, the gateway records the effective `allow`,
`deny` and `require_approval` lists. It expands bundle labels in all three lists
and retains deny patterns. The `require_approval` list includes tools
that would need approval without any arguments. A particular action may
need approval even if the tool isn't listed. **Ask me before it changes
anything** can put tools on this list even under **No limits** or with
questions skipped. The gateway attaches the record to the delegated assembly
report and emits it in the `ContextAssembled` event.
The child's model is told which tools its definition names that it
[starts without](#tools-it-does-not-start-with). It does not receive the
lists themselves.

## Topic-targeted session creation

A session is created in a specific topic through a path-based endpoint:

```
POST /api/topics/{topic_id}/sessions
```

The request body is the same `CreateConversationRequest` used elsewhere
(with optional `selected_model_id`, `agent_id`, `effort`, `permission_preset`,
`ask_before_changes` and `permission_preset_confirmed` fields), or it can be
omitted entirely. `permission_preset` starts the session with that way of
running in place of its topic's, and `ask_before_changes` says whether it asks
before changes. `unrestricted` takes effect at once only with
`permission_preset_confirmed` set to `true`, which says the person has
confirmed it, or where they have asked not to be asked again. Otherwise the
session starts with its topic's and the question a switch asks waits in it. The endpoint returns 201 on success or 404 if the topic is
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

Unless an agent is given another folder, writes go only to the workspace (when its grant allows), the workspace's git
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

### When an agent lacks something

An agent that is stopped is told what stopped it, what is open to it, and how
to name the one thing it lacks. How the conversation runs decides what happens
when it does:

| How it runs | What the agent names |
|---|---|
| Only what you gave it | You are asked |
| Gets what it needs | It has it, unless it is on the list below, which you are asked about |
| No limits, but asks about the short list | It has everything, unless it is on the list below |
| No limits | It has everything |

The agent names one thing at a time. What it takes for the turn expires
when the turn ends. A tool on a deny list stays denied under every
choice. A read-only attachment limits file tools and sandboxed commands.
**Commands outside the sandbox can still write there**, including under
**No limits**.

| What it can name | How far it reaches |
|---|---|
| A folder to write in | That folder and what is inside it. Your home folder is the exception: it opens the files directly in it and the folders whose names start with a dot, where programs keep their settings. Your own folders, such as Documents, are each named |
| A tool | That tool |
| A website on this machine or your network, such as a development server | That site, in the browser and when it fetches a page. Swage's own address is never opened |
| A local service, by its socket | That socket, or the folder of sockets it named |
| Running without the sandbox | The one command that asked for it |

The list below is [what waits for your yes](#what-waits-for-your-yes), and the
tools and logins you marked to be asked about first. Where nobody is there to
answer, such as in a schedule's run, the question is [left with
you](#a-question-that-waits) and the agent goes on without the thing.

**Activity** has one record for each thing an agent had, took, asked you for or
was refused, whether a command, a file tool or a program such as Codex needed
it.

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
`egress_connection` event. The proxy allows sites the run has, including
hosts in `sandbox.egress_hosts` (an exact host, or `*.suffix` for a host and
every name beneath it), subject to your list and any limits passed on with
the work. Other connections are refused unless a [plugin you
chose](#requests-beyond-the-grants) allows them. An agent can ask for a site
by naming it with the command. Removing a host from `sandbox.egress_hosts`
takes effect from the next turn. No connection made before that stays open: a command
and a Python run end with their turn, and a plugin's process that is kept for
later calls loses its connections when the turn that called it ends. The
browser an agent drives has a list of sites of its own, and also opens a host
written out in full on this one, but not one that only a `*.` pattern covers.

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
tells the agent that the sandbox refused it. It is told of a host the recording
proxy turned it away from, too, and so is a plugin's tool that fails after
connecting to one, where the call or its failure names the host. An agent can
have a local service for the rest of its turn by naming its socket, and a host
by naming the site: see
[When an agent lacks something](#when-an-agent-lacks-something).

To let every command use a service through its local socket, add the socket, or
a folder of them, to **Local sockets** under **Settings → Security**, for the
install or a topic. An agent granted `security_settings` can add it too,
once you say yes. The list is `local_sockets` in that scope's `config.toml`:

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
so if a command needs that address, include the name in
`sandbox.environment_passthrough` and allow the bus socket separately. Naming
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
  turned off, or under **No limits**, a command can do whatever you can.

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
| `sandbox.egress_hosts` | `[]` | Under `network = "proxy"`, the hosts open to a run subject to its limits: **Hosts reached without asking** under **Settings → Security**, shown there only with that network |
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

With the sandbox enabled, **Only what you gave it**, **Gets what it needs**
and **No limits, but asks about the short list** all try to start it. **No
limits** runs without it by choice. If startup fails, an attended turn asks
whether to run without isolation, even with ordinary questions skipped.
If you agree, this turn and later attended turns in the same conversation
can run without the sandbox whenever it fails to start. A turn whose
sandbox starts still runs in it. The approval never reaches unattended work.
A refusal leaves the turn **Failed** and the next message asks again. The
question waits until you answer it, unless you set it
[a timer](#timeout-behaviour).

An unattended turn fails, naming what stops the sandbox and the ways out.
If a delegated agent's sandbox cannot start, the agent that asked for the
delegation gets the refusal back as an error. No delegated turn starts.
Setting `allow_degraded_execution` to `true` runs such turns without the
question, for attended, unattended and delegated turns alike. A topic's or
agent's own configuration can set either setting differently from the
install's, and the turn follows its own.

The audit trail tells these apart. A sandbox that failed to start is
recorded as a failed setup, whether or not anything then ran; a turn that
runs without the sandbox it was meant to have is recorded as degraded,
however it was allowed. A delegation's records belong to the conversation
and turn that delegated, so they appear when you look at that
conversation.

`python_execute` is offered wherever a Python runtime is found, and a program
runs where the turn's commands do:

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
handled the same way: an attended turn with any limits asks,
and any other turn fails.

## When an agent asks you something

An agent can ask you what only you can settle: which of two layouts you want,
or what an unclear request meant. The question appears above the message box,
often with answers to pick from, the one the agent advises first. Pick one,
write your own answer, or choose **Let the agent decide**. **Activity** lists
the open questions of every conversation, and a linked chat gets them too:
reply to the message, or begin or end your answer with the `#q` code it shows.
Write a number to pick a suggested answer, “you decide” to leave it to the
agent, or your own words, which reach the agent as you wrote them. If Swage
can’t use your answer it says so, and you can reply to that message to try again.
Wait for the whole question to arrive. If Swage closes before it has, it sends
the whole question again when it next starts. If the question has closed, send a
new message without the code or reply link to start work.

A chat you answer from hears what came of it: the agent’s reply, or that the
work stopped without one because Swage closed or its conversation was deleted.

A question either waits for you or is optional:

- While one **waits for your answer**, the agent stops at it. If you send a
  message instead of answering, the agent reads that and goes on. From a linked
  chat, the agent goes on without the answer and takes your message up next.
  **Queue** leaves the agent waiting.
- An **optional** one leaves the agent at work, and your answer reaches it as it
  goes. When the agent finishes, it decides whether the question still matters.
  Then the question either waits for you, and your answer starts the agent
  again, or closes. One you have begun to answer stays until you send or discard
  the draft.

The agent can reword a question or take it back while it is open. What you typed
stays, the question is marked as changed, and if you had already answered the
earlier wording the agent is told which one you saw. Closed questions stay in
the conversation to be read.

An answer tells the agent what you want. It never gives permission: whatever
[needs your yes](#approval-flow) is still asked for, and no agent can answer for
you. A "yes" can be meant for either, so beside an agent's question it
[changes nothing](#a-yes-beside-an-agents-question).

A schedule's run can ask too. It ends without holding anything up, and your
answer takes the work up again. To get its questions in a linked chat, choose
that chat as a destination for the schedule before the run starts. Removing
the chat from the schedule stops it receiving or answering the run’s questions.
Clearing the run history leaves the question with the same destinations.
If the chat has a separate conversation, deleting that conversation leaves
the chat linked. You can still answer there and receive the report.
Unlinking a chat or linking it to another conversation stops further parts
of a question and the reply to your answer going there, and any notice that no
reply will come.
Helpers and workflow workers cannot ask you.

Every agent in a conversation can ask, whatever tools it was given. To switch
that off, add `ask_person` to **Tool deny rules** under **Settings → Tools**, or
to one agent's `deny` list.

### How long an agent waits

An agent waits for as long as you take. To let it work round a question you have
not answered, set **Wait for your answer** under **Settings → Tools**, in
minutes, or `question_minutes` under `[hitl]`. Beginning an answer stops the
clock until you send or discard it. When the time runs out, the agent goes on
without the answer, and you can still give one until it finishes. One that had
already finished starts again once, to go on without your answer. An agent
with the `settings` tool can change this too, once you say yes to it.

## Approval flow

When an agent needs your yes, Swage puts the question in the conversation, in
words that say what would change and name the folder, topic, secret or agent
as you know it. The call itself is one step away, under **The call**. Swage
writes the question and only you can allow it; no agent can answer for you.

In the browser, use the buttons on the question. Anything you type in
the message box goes to the agent, even “allow”. **Queue** leaves the
turn waiting for your decision. **Steer** lets the agent go on without
permission when it can.

You can also speak your answer or send it in a linked chat. Examples
include "allow", "allow for this topic" and "don't allow". A plain
"yes" or "no" does as well, unless the agent has
[asked you something too](#a-yes-beside-an-agents-question).
In a linked chat, if your reply could answer more than one
question, Swage leaves them all open and asks which one you mean. Add the
number shown beside that question to your answer, as in “allow #3” or “allow 3”.
In Telegram you can also use **Reply** on the question itself. Only that
question can take the answer. If you include a number, it must match.
A message with other words, or one that starts with a slash, goes to the agent. If a question runs out just as you answer it,
or cannot be allowed for whom you say, Swage says that your answer changed
nothing. Asked to use a page yourself, you open it with **Open the page**, since
saying yes does not do it. You can say "not now" by voice or in a linked chat.

Swage can ask about a call and the access it needs together. The question
says which folder or login the call needs and for how long. If you refuse,
the call does not run.

You can see a second question if Swage discovers that the change would
also alter an agent's permissions. For example, deleting a topic's agent
definition can bring a global definition with different tools back into
use. If you ask before each change, the first question is about deleting
the definition and the second is about changing which tools the agent
may use. Refusing the second leaves the definition in place.

A question about a schedule's or a helper's work goes to the conversation the
work belongs to and, where that is nobody's conversation, to every linked
chat.

### A yes beside an agent’s question

When an [agent’s question](#when-an-agent-asks-you-something) is open as well,
or has only just closed, a plain "yes", "no" or "approved" could be meant for
it. So could "keep it" or "put it back" where Swage asks whether to
[keep a change](#changes-that-go-back-unless-you-keep-them). Swage changes
nothing and tells you which words to use:

- **For the permission or the change**, say "allow" or "don't allow". "Allow"
  keeps a change and "don't allow" puts it back. The buttons on Swage's question
  do the same.
- **For the agent**, answer on its question. In a linked chat, reply to that
  message or use its `#q` code.

A linked chat goes on showing an agent's question after it has closed, so there
a plain "yes" never reaches past one to a permission asked for above it, however
long ago the question closed. A permission asked for below it can still take a
plain "yes".

Where the agent ended its reply by asking you something in ordinary words and
waits for you, a plain "yes" or "no" goes to the agent.

### What you can be asked

| Question | When it is asked |
|---|---|
| A tool's call | You chose to review each change, or the session [reviews the call](#default-grants) because you listed the tool, the action [widens access](#configuration-in-conversation) or it can make changes after the sandbox failed to start |
| Trusting a skill | In a sandboxed turn, a call that needs review loads a skill or runs one of an active skill's scripts directly |
| A location, for reading or for writing | A file tool reaches a directory outside the session's granted locations, or a shell command asks to use a location that needs your permission |
| Running without the sandbox | The sandbox could not start (see above) |
| A secret, on a website | The agent asks the browser to type a stored secret, and the browser's typing needs review |
| A site, for the browser | The browser is driven to a site it has not been allowed, including one a page redirects or a form submits to |
| An administrator command | The agent wants to run a command or script with `sudo`. Check the computer and login before [choosing what to allow](guides/run-administrator-commands.md#ask-for-the-work). |
| A login | The agent wants to use a login you marked to be asked about first or, under **Only what you gave it**, any login that names no agents. Choose the agent by name [under the login](interfaces-and-tooling.md#logins) and it has the login without this question, unless you marked it |
| Using a page yourself | The agent asks you to do something on a website that only you can, such as signing in with a code (see [Using a website yourself](interfaces-and-tooling.md#using-a-website-yourself)). It is asked however the session runs, since nobody else can do it |
| Something on the list | An agent needs something that [waits for your yes](#what-waits-for-your-yes) |
| What a schedule needs | An agent makes or changes a schedule whose runs will need something that waits for your yes |
| Keeping a change | An agent changed the model or the voice you talk to Swage with ([below](#changes-that-go-back-unless-you-keep-them)) |
| Switching to no limits | You choose **No limits** from the conversation's **Permissions** menu |

### How far an answer reaches

| Your yes is for | Where it applies |
|---|---|
| Just this once | The one thing you were asked about: a login for the one command, and a folder until the agent has finished its turn. The question says which |
| This conversation | Later questions in the same conversation, across gateway restarts |
| This topic | Every conversation of that topic |
| This schedule | Every run of the schedule, also after its instructions change |
| This task | Whoever does the task |
| This agent | That agent, everywhere |
| Every agent | Every conversation of the install |

A question offers the ones that make sense for it. "This topic", "this
schedule" and "this task" are offered only for work that has one. In a
schedule's run a yes is for the schedule unless you say otherwise.

A remembered tool approval covers later calls within the scope you chose.
For a tool reviewed as a whole, that includes all its actions. For a tool
reviewed by action, it includes only that action. For example, allowing
`browser_act` to click does not allow it to type. For a
[plugin install](interfaces-and-tooling.md#installing-from-a-conversation),
the arguments, package and effects must all match. For an [administrator
command](guides/run-administrator-commands.md#ask-for-the-work), you
choose whether it covers other commands on that computer with that
login. **Ask me before it changes anything** still asks about each change.
A site is never allowed for one time alone.
Where the list applies, each change to how freely agents run or to the
list is asked about by itself, and a yes to one says nothing about the next.
Running without the sandbox is answered for the conversation. Running a
topic or the whole install without it
is a setting under Security.

A remembered answer covers what you were asked and nothing more. When you pick
one that lasts longer than this once, the question says beneath the buttons
what it will allow. Allowing one tool says nothing about another tool, or about
a location: what else a call's question asked for is allowed for that call or
that turn alone, however long you allow the tool for. Trusting a
skill covers loading it and running its scripts directly, also after its
files change.
Allowing a secret on a website covers that secret on that site alone, and
allowing the browser to type never covers typing a secret. Allowing a
location for reading does not allow writing to it: the first write there
asks again. Allowing it for writing allows reading as well.

A location answer normally covers the folder and everything inside it,
for file tools and sandboxed commands. A remembered answer to write in
your home folder covers files directly in it and folders whose names
start with a dot, such as `.config`. To write in Documents, the agent
needs permission for that folder separately. See [When an agent lacks
something](#when-an-agent-lacks-something).

A private place inside a folder, such as Swage’s data root or a store
of keys, needs an answer naming that place itself. A read-only attachment
blocks a remembered write grant where it governs the path, even when it is
untrusted. Swage checks the deepest covering attachment that is trusted or
read-only. A more specific trusted writable attachment can grant writes
inside its own folder. A question about a single file outside the granted
locations asks about the folder that holds it, so allowing it allows that
whole folder; a private file the
folder's answer would not open, such as `~/.netrc`, is asked about by its
own path. An agent you
delegate to uses the answers given for its topic, its agent, its task, the
schedule it works for or everywhere, and work already handed on has what you
allow after it began.

Where the call would type a stored secret, the question names the secret and
the address of the page it would go into. **Waiting on you** in **Activity**
offers the same answers as the conversation, with a link to the conversation
that asked.

### A question that waits

A waiting question holds up nothing else. If you say something else instead of
answering, the agent goes on without the answer and the question stays open.
Messages still queued when you press **Stop** stay held, and your next message
sends them with it.
Work nobody attends, such as a schedule's run, leaves its question with you and
carries on with what does not need it. A question stays open when the gateway
restarts. When you answer, the agent is told and takes the work up again, in
the branch of the conversation it was doing it in. A question with a
[timer](#timeout-behaviour) keeps it.

If you allow a folder **just this once** after the agent has stopped waiting,
it opens for the turn your answer starts. The agent can use the folder
throughout that turn, even if it starts with a different file. The permission
ends with that turn, even if the agent never used it. A yes for one tool
call, administrator command or login still covers only the call shown.

A denial is not remembered. If you change your mind, open the refused call
and choose **Allow after all**. Your answer applies to the question you
chose. Other refusals stand.
What a schedule was refused is also listed with the schedule on the
**Schedules** page.

### What a schedule is allowed

An agent that makes a schedule for you says what its runs will need, and Swage
asks you for what of that waits for your yes, once, as the schedule is made. The
question shows the script the runs start with, where there is one. If the
schedule changes before you answer, the question changes with it, and it goes
when the schedule is deleted. If each run opens a fresh conversation, allowing
something for the conversation that made the schedule leaves the schedule’s
question open.

For [administrator commands](guides/run-administrator-commands.md), the
agent can declare several commands and computers together. The question
covers the listed actions or, if you choose, any administrator command
for each computer and login shown. Other permissions in the question stay
the same.

Your yes covers the schedule's runs and the work they start. It does not
extend to a message you send later in the same conversation. **Forget**
takes that permission away from later runs.

If the instructions, script, what it needs, what follows it or the check
changes, the schedule keeps your permission. When an agent made the change,
Swage tells you what changed in the conversation it was made from, or in one
of the schedule's, and in its linked chats. If the schedule has no
conversation, Swage opens one and uses it for every later notice about that
schedule. A change you make yourself on the **Schedules** page is not told to
you again: the page shows what the schedule does, the whole of its check
included, and what it may do. If you reconsider a refusal after the work changes,
Swage shows you the current work before accepting your permission. A run
that needs something nobody named asks then, and that answer belongs to
the schedule too.

A [script the schedule runs first](interfaces-and-tooling.md#scripts-in-schedules)
has what the schedule was allowed. It cannot ask for more: one that needs a yes
you have not given fails its run, which says what to ask an agent for.

### Changes that go back unless you keep them

A model that does not answer, or a voice that says nothing, could leave you
with no way to put it right. So when an agent changes the default model, the
model of your conversation, or the voice settings, the change takes effect and
Swage asks whether to keep it. The same goes for what the model that answers you
depends on: the address and key of its provider, the provider's model behind its
name, and whether it is offered at all.

Say "keep it" and the change stays. Say "put it back", or nothing for ten
minutes, and it goes back to what it was, also if the gateway restarted
meanwhile. Each setting goes back by itself. Once you have set one yourself, or
said to keep it, it stays as you left it, even where you picked what the agent
had picked. If an agent changes something else in the meantime, Swage asks about
that separately, and the time you have for the first question stays the same.

A key an agent gives a provider that answers you is stored beside the earlier
one, so that the earlier one can go back. Both are listed under Logins, and you
can delete the one you no longer need.

A setting sometimes cannot go back, for example because the model that answered
before has been removed. Swage then tells you, in the conversation and in any
linked chat, what stays, why, and where you can change it. The rest still goes
back.

If you delete the conversation or topic the question was asked in, the change
goes back, unless you have said to keep it. You can always delete them: if
something cannot go back, Swage tells you what stays. Deleting a schedule leaves
the question about a change one of its runs made, and you can answer it in that
run's conversation.

The question is put in the conversation the agent is working in or, where it
changed the model of a linked chat, in that chat. Nobody is asked about a change
to the model of another conversation, since you still have the one you are in.

### The record of your answers

Every question, from the moment it is asked,
every answer, and every remembered answer is in the audit trail.

**Settings → Security** lists every answer the install remembers under
**Allowed without asking**, with where each applies; a topic's own Security
tab lists those given for that topic and for single sessions in it. **Forget**
removes one: Swage asks again from the next turn, and a forgotten folder, site
or local service is closed to a running turn too, from its next command or
browser step.

### Timeout behaviour

These timers are for requests for permission. A question about the work has [its
own](#how-long-an-agent-waits). A request for permission waits until you answer
it or stop the turn, however long you are away. To give these requests a timer, set **Approval
timeout** under **Settings → Tools**, or `hitl.timeout`, in seconds. When a
timer runs out the **Timeout policy** applies. **Deny request and continue**
(`reject`), the default, treats the question as refused, tells the agent, and
lets the turn go on. **Stop the turn** (`interrupt`) ends it, with no further
tool calls or completions. The question whether to run without the sandbox is
the exception: refusing it, or letting its timer run out under **Deny request
and continue**, fails the turn.

A question stays open across a gateway restart, unless its timer ran out
meanwhile. The turn that asked it is interrupted by the restart, and the work
is taken up again when you answer. A question about running without the
sandbox ends with its turn. The next attended turn asks again if its sandbox also fails to start.

Each kind of question can have a timer of its own, in a table named for the
kind — `tool_call` (which also times questions about loading a skill, running
its scripts, or typing a secret into a website), `location`, `site` (which
also times being asked to use a page yourself, and stops while you have it),
`unsandboxed` or `unrestricted` (the confirmation of a switch to no
limits). A field the table leaves out is taken from `[hitl]`:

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

When a file request goes beyond the folders you’ve allowed, Swage
applies your rules. If you’ve chosen a plugin to decide requests, it
can decide some of them for you, even in unattended work.

When a request still needs your approval, an attended turn pauses to
ask you. An unattended turn leaves the question in **Activity** and
continues without the call. You can answer it there later. This applies
to turns started by scripts, schedules, workflows, delegations, another
conversation’s agent or a message in a linked chat.

Swage's own data root — its database, memory pages and secret store — and the
places in your home that hold keys and credentials (`~/.ssh`, `~/.gnupg`,
cloud and cluster credentials, token files) count as outside the granted
locations even when an attached workspace contains them: the file tools ask
before reading or writing there, and the question says what the place holds. A
sandboxed command does not see them either: they are masked out of its view.
Only an answer naming the private place itself opens it (see [How far an
answer reaches](#how-far-an-answer-reaches)).

You can give a plugin permission to decide individual file requests and
connections through the proxy. Enable a plugin that provides the `judge`
slot, then choose it under **Settings → Turn graph → Decide requests for
files and sites**. Choose **Use my rules and ask me** to stop using it.
Swage supplies no judging model. The installation’s old `[judge]` model
setting has no effect. Start a new turn to use a newly selected plugin.

The plugin sees the request, the task when available and any reason the
agent gave. Things on your list still wait for you. With **Ask me before
it changes anything**, file requests that need approval go to you. For an
attended file request the plugin can decide when confident. Otherwise you
are asked. For an unattended file request or a proxy connection the plugin
has to give a clear yes for the request to go through. A yes applies
once. Each decision is recorded as a `request_judged` event. File calls
made inside a Python program do not go to the plugin.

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
| `compaction_threshold` | unset (automatic) | When to compact — `{ messages = N }` or `{ tokens = N }` |
| `diagnose_failures` | true | Let Swage diagnose repeated failures and use its notes in place of older messages |
| `diagnosis_reader_model` | unset (session's model) | Model for the diagnosis readers during wall succession |
| `diagnosis_synthesis_model` | unset (session's model) | Model for the diagnosis synthesis during wall succession |

**Settings → Tools** has the assembly, its timeout and the budget, under
**What a turn is given**; the rest are set in a `config.toml`. A
`compaction_threshold` whose count is not above zero is refused. Settings refuses a new
diagnosis model that matches no available model or alias. If you enter an
unknown name by hand, the error can wait until a diagnosis runs.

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
`context.opening`, `context.tool_offer` and `browser.snapshot_priority` serve their default until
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
| `context.tool_offer` | How much of the tool list a [new conversation receives](#what-a-conversation-opens-with) | `discover`, and `in-full` once the location has an entry of its own |
| `context.opening` | Whether a conversation goes on [opening as it was first sent](#what-a-conversation-opens-with) | `kept-as-first-sent`, and `built-each-turn` once the location has an entry of its own |
| `context.material_quoting` | How much reference material a turn quotes whole | `short-whole-v1` |
| `task.prompt` | The prompt of a task definition, in a session that runs one | `definition` |
| `prompts.memory_curator` | The memory curator's instructions | `default` |
| `prompts.succession_summary` | The instruction a conversation summary is written under, chosen when a session first needs one | `default` |
| `prompts.model_check` | What a model is told in the requests that [find out what it does](interfaces-and-tooling.md#what-swage-finds-out-by-asking-a-model), chosen for each check | `authored` |
| `prompts.delivered_material_frame` | The frame around material another conversation wrote, such as a delegated agent's result | `authored` |
| `turn.closing_account_request` | The request for a final account when the model's last round after tool rounds returns none | `authored` |
| `turn.open_questions_request` | The request to settle the [questions](#when-an-agent-asks-you-something) an agent leaves open as it finishes, chosen when a session first needs one | `authored` |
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
work since the last cut. The first summary opens the conversation after
the standing instructions. From the second cut onwards an account drawn
from the individual summaries takes its place. The current request,
corrections and the latest tool exchange stay together. Changes to the
[opening](#what-a-conversation-opens-with) are restated on the current
request when earlier messages go. An installed program that keeps its
own conversation manages its own space.

Expand a compaction in the conversation to read the summary and any
account written then. The original messages stay available, and an
agent with the `conversation` tool can search and read them. A branch
inherits only what was written by the point where it starts. If an
account update fails, the last account and newer summaries stand in
until the update succeeds, provided they fit. A refusal for length
allows one shorter attempt. If there is nothing left to shorten or
the second attempt is refused, the turn stops.

A separate context `budget` can limit what the default assembly takes
from history in the first place. It drops whole old rounds, keeping
system messages and the latest exchange even if they alone exceed the
budget. A script's assembly gets a warning in the report if over budget.

### Wall-triggered succession

When a session's calls or turns keep failing, Swage has models work out what
went wrong and carries the session on from their account in place of the older
messages, however small the context still is. Such a repeated failure is
called a wall. Swage finds one in the six most recent completed, incomplete,
failed or interrupted turns. A successful tool call, including an edit or
a passing check, starts both counts afresh. Swage looks for either of
these patterns since the last success:

- three failures of the identical tool call (same tool, same arguments)
  even with other failures in between, or
- at least five failed tool calls and failed turns combined.

Where both hold, the repeated call is the one reported. Turn off **Diagnose
repeated failures** in Settings or set `diagnose_failures = false` under
`[context]` to keep the usual history and size limits even when calls
keep failing. The limit on repeated calls in a turn still applies.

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
