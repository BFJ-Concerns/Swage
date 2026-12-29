---
description: First-session walkthrough — start a session with or without a topic, optionally attach a workspace, choose the agent it runs under
---

# First session

Prerequisite: a running gateway with a provider and a default model
([Provider setup](interfaces-and-tooling.md#provider-setup)). A topic and a
workspace are optional. The session-creation routes' accepted fields and
refusals are in [Topic-targeted session
creation](agents-and-permissions.md#topic-targeted-session-creation).

## Starting a session

Omit `permission_preset` and `ask_before_changes` to use the scope default.
[Check the starting agent](#start-a-conversation-with-a-chosen-agent) and
its `session_start` before overriding either field.

Create a session in the general scope, then send to it. For a topic, create
it with `POST /api/topics/{topic_id}/sessions` instead:

```sh
curl -X POST http://127.0.0.1:3000/api/conversations \
  -H 'Content-Type: application/json' -d '{}'
curl -X POST http://127.0.0.1:3000/api/turns \
  -H 'Content-Type: application/json' \
  -d '{"conversation_id": "<id from the first response>", "message": "Hello."}'
```

`POST /api/turns` needs `conversation_id` and `message`; `thread_id`, `model`,
`attachments`, `output_schema`, `compaction_focus` (what a summary of earlier
messages should keep to) and `retry_of` (the failed turn whose request this
sends again, with the same `message` and `attachments`) are optional. It
answers `202` with a `turn_id`; poll `GET /api/turns/{turn_id}` until `state`
is none of `queued`, `pending`, `processing`, `awaiting_approval` and
`delegating`. The turn runs unattended. To read the reply as it streams, see
[Stream a conversation's
events](interfaces-and-tooling.md#stream-a-conversations-events).

The web UI opens on **Sessions** with a new session ready to write: a
**Topic** list above the page takes a topic (or **General (default)**), and
the composer takes the agent. The conversation is created (`POST /api/topics/{topic_id}/sessions`,
or `POST /api/conversations` for the general scope) by whichever comes
first: the first send, or attaching a text file or folder, whose material
registers against a session. Images stay in the composer until the send.
Opening the composer alone creates no session. A folder import that
passes the file-count check creates the session before reading candidate
files. The session can remain even if the import skips every file. **New
topic…** in the **Topic** list, and **New topic** under **Topics** in
Settings, create a topic (`POST /api/topics`) without starting a session.

`GET /api/sessions` lists recent sessions across scopes by their latest user
or assistant message. It excludes `memory_curation` sessions without an
`attended_session_id`. Each preview shows the latest user or assistant message
(tool and system messages never replace the preview). Automated sessions are
grouped beneath their source (`entries[].automated` under a `conversation`,
`schedule` or `workflow_run` source). A session carries `agent_display_name`,
and a workflow's worker also `workflow_worker`: its run's `run_id`, `run_name`
and `run_given`, and the `label` the run gave its current or last work. A
`workflow_run` source carries the run's `label` and, as `given`, what it was
started with. `GET /api/topics/{id}/sessions` and the sessions of `GET
/api/operator/model-calls` carry the same `workflow_worker`
(`workflow/run_naming.rs::ListedNames`).
`?topic_id=` narrows the list to a
topic; `?archived=` (boolean) lists the sessions the inactivity sweep has
hidden (`[sessions] archive_after_days`, default 7; a turn on an archived
session unarchives it). An archived conversation stays in the default list, as
the `source` of its entry, while an automated session it heads is not
archived. Every session records its origin (`SessionOrigin`: `direct`,
`schedule_run`, `workflow_worker`, `delegation`, `memory_curation`). Selecting
an entry whose source is a `conversation`, or an automated session in a group,
opens it (`/conversations/{id}`, or
`/conversations/{id}/surfaces/{surface_id}` with a surface open). A
`workflow_run` source opens `/workflow-runs/{id}`, and a `schedule` source
only opens or folds its group.

## Topics

`GET /api/topics` returns the default scope under `general` and explicit
topic choices under `topics`. Both carry the same settings. Use `general.id`
on the topic settings routes, including workspaces, security, starting
agent and default surfaces. General cannot be deleted. Start a General
session with `POST /api/conversations`. It carries no `topic_id` on the
wire. A schedule with no topic also runs in General.

A session's memory context holds General's profile and the index of
General's entries in every scope, and in a topic the topic's entries too;
no other topic's entries (`memory.rs`, `load_memory_index`). A workflow
worker's session is not given it automatically (`turn/context.rs`,
`session_carries_memory`).

The orientation names the scope and its working directory. A trusted,
readable active workspace takes precedence. With no active workspace,
the topic's trusted default is used. Otherwise the session uses
`scratch/general/sessions/<session_id>` or
`scratch/topics/<slug>/sessions/<session_id>` under the data root.
Renaming a topic preserves its slug and data directory.

- `DELETE /api/conversations/{id}` returns `stopped_work`, a boolean,
  for the deleted session.
- `DELETE /api/topics/{id}` deletes the topic and its conversations. It
  returns `conversations_deleted` (count), `conversations_stopped` and
  `workflow_runs_stopped` (arrays of IDs). General cannot be deleted.

Both responses also include `schedules_deleted` (each with `id` and
`message`), `folders_removed` (paths) and `folders_kept` (each with
`path` and `because`). Check the last list for files left on disk.

Swage removes a deleted session's scratch directory and a delegated
session's `delegation-<id>` output directory where possible. A helper
without a workspace or placement works in its recorded output directory
across calls. Attached folders stay on disk. A session folder also stays
if it contains or lies within a topic attachment, a remaining worker's
placement or a location covered by a remembered answer outside the
deleted sessions. Swage keeps a folder replaced by a link, containing
a mount (including a bind mount), or impossible to check, read or remove.
Links inside a removed folder are unlinked without following them.

Topic deletion also reports remaining work folders (including schedule
scripts) under `scratch/topics/<slug>/sessions` and the topic directory
`topics/<slug>` in `folders_kept`. Its settings, agents and memory stay
there. New topics skip slugs already on disk.

Each deleted session is announced with `session_updated` once its row is
gone, for a topic's deletion as for a session's own. A page open on one reads
it again on that signal, is answered 404 and leaves it
(`open-conversation-updates.ts`); `settings_changed` from a topic's deletion
moves a session not yet started in that topic to the general scope.

Whether an attached folder is at its path is looked at as each turn begins
(`turn/workspace.rs`, `load_workspace_attachment_access`); the attachment's
stored `is_missing` is what the workspaces route last recorded and decides
nothing for a turn. A missing folder grants nothing and is never created: a
session whose working folder it is works in its scratch directory, and
`file_write` into the missing path is refused. The orientation names the
folder on every turn, and a `platform` message tells the conversation once
for each disappearance, and again where the path comes to lead somewhere else
(`turn/missing_workspaces.rs`). A folder back at its
path is used from the next turn.

A path access was granted at is recorded with every link resolved, so one that
resolves to anything else has had a link put into it since, and grants nothing
(`led_elsewhere` in `tool/workspace.rs`). An attachment so found counts as
missing, with the place in `leads_to` (`workspace_place`), until it is relinked
to it. An attachment without write access still limits writes at that place:
for the file tools in `require_attachment_write_access`, and for commands
through `TrustedWorkspacePolicy::read_only_limits`, which a running turn's
sandbox watches for a path that comes to lead elsewhere. The same is asked of a location the person allowed
(`SessionAnswers::locations`), of a placed worker's directory each time the
worker runs or hands work on (`reauthorise_recorded_placement`), and at each call
of a running turn, of the file tools' roots and of what its sandbox opens
(`turn/sandbox_policy.rs`). The folders Swage makes for a session's scratch or
a worker's worktree hang off the data root as configured, unresolved: a link
at the data root or at a folder of Swage's own under it is the operator's, and
only one at or below the folder Swage made counts (`led_elsewhere_under`).

## Attach, trust or detach a workspace

Use the topic UUID and the attachment UUID returned in `id`. Requests
with a body send JSON.

| Request | Body | Result |
|---|---|---|
| `GET /api/directories?path=/path/to&nearest=true` | None | `{path, parent, directories: [name, ...]}`: the folders in `path` on the gateway host, hidden ones included. `path` omitted lists the home directory. With `nearest=true` a `path` that cannot be opened lists the nearest folder above it that can, or the home directory where none can, which the answer's `path` names; without it the answer is 422. |
| `GET /api/topics/{topic_id}/workspaces` | None | `{workspaces: [...]}` |
| `POST /api/topics/{topic_id}/workspaces` | `{"path":"/path/to/workspace"}` | 201 and the new attachment |
| `PUT /api/topics/{topic_id}/workspaces/{workspace_id}/trust` | `{"is_trusted":true}` to trust, `{"is_trusted":false}` to revoke | Updated attachment |
| `DELETE /api/topics/{topic_id}/workspaces/{workspace_id}` | None | 204. Removes the attachment; the files stay on disk. |

The path must exist on the gateway host and is canonicalised. Use an
absolute path. The attach request also accepts `label`, `set_as_default`
(default false), `active_session_id` (a session in the same topic),
and `permissions` (default `["read","write"]`; use `["read"]` to disallow
writes; `[]` also means read only). A topic's first attachment
becomes its default; set `set_as_default: true` to make a later one the
default in its place.

Attaching a folder trusts it: the file tools can work in it from the agent's
next call, a running turn included, and its workspace guidance applies from
the next turn. An untrusted attachment grants no file access and contributes
no `AGENTS.md`. Revocation takes effect for file tools and sandboxed commands
at their next call, including in a running turn. A read-only attachment still
blocks writes where it governs the path: by the file tools under every
preset, and by a command only while the turn is sandboxed (not under `unrestricted`, nor with
`sandbox.enabled` false). A deeper trusted writable attachment can grant
writes inside its own root. The nearest attachment decides for a delegated
worker's `cwd` too, at every further hand-over
(`TrustedWorkspacePolicy::nearest_attachment_allows_write`). Revocation keeps
the access mode and attachment. Detach clears active references to it. Later
turns use the remaining default attachment if eligible, or session scratch if
none is eligible. Revoking or detaching the working attachment removes its
grant. A trusted parent folder or a separate answer can still cover the
working directory. With read access alone, sandboxed commands can continue
there but cannot write there. Without read access the next sandboxed command
is refused. File tools need fresh permission for paths no grant covers.

## Start a conversation with a chosen agent

The composer of a new session offers the
built-in **Assistant** (`gateway`) and authored definitions visible
in the selected scope. General-scope definitions shadow global definitions
with the same id in sessions without a topic. Choose the agent before sending
the first message or attaching a text file or folder. Either action creates
the conversation with the selected `agent_id` and opens it.

Read `GET /api/topics/{topicId}/agent-definitions` for the selected topic
or `GET /api/agent-definitions` for General. Find the entry in `definitions`
with `is_default: true`. Its `id` is the agent Swage uses when you omit
`agent_id` from `CreateConversationRequest`. The topic's own choice takes
precedence, including for General. Only a topic without a choice inherits
the installation's choice. If neither has one or the chosen agent is
missing or unselectable, Swage uses `gateway`.

To override the choice, send a selectable definition's `id` as `agent_id`.
Check the chosen entry's `session_start` for `permission_preset`,
`ask_before_changes` and `sandbox_enabled` when available.

Every conversation read (`ConversationResponse`,
`ConversationSummary`, `ConversationDetail`) carries the `agent_id` the
session runs under. See
[Agents and permissions — Effective agent registry](agents-and-permissions.md#effective-agent-registry)
for what the registry contains and how definitions shadow.
