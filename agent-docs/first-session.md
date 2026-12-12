---
description: First-session walkthrough — start a session with or without a topic, optionally attach a workspace, choose the agent it runs under
---

# First session

After the gateway is running and a provider is configured (README), a
first session needs nothing else. A topic and an attached workspace are
optional — they give agents their own memory, file access and
project guidance, but a conversation can start without any of them.

Configure a provider and choose its default model through
[Provider setup](interfaces-and-tooling.md#provider-setup) before sending a
message. Provider setup comes before any sandbox or tool approval. A small
first tool request, such as asking the shell to print its working directory,
checks that the configured route can answer and run a tool.

## Starting a session

The web UI opens on **Sessions** with a new session ready to write: a
**Topic** list above the page takes a topic (or **General (no topic)**), and
the composer takes the agent. The conversation is created (`POST /api/topics/{topic_id}/sessions`,
or `POST /api/conversations` for the general scope) by whichever comes
first: the first send, or attaching a text file or folder, whose material
registers against a session. Images stay in the composer until the send.
Opening the composer alone creates no session. A folder import that
passes the file-count check creates the session before reading candidate
files. The session can remain even if the import skips every file. **New
topic…** in the **Topic** list, and **New topic** under **Topics** in
Settings, create a topic (`POST /api/topics`) without starting a session.

`GET /api/sessions` lists recent sessions across scopes by their latest
user or assistant message. It excludes `memory_curation` sessions without
an `attended_session_id`. Each preview shows the latest user or assistant message (tool and
system messages never replace the preview). Automated sessions are grouped
beneath their source (`entries[].automated` under a `conversation`,
`schedule` or `workflow_run` source). `?topic_id=`
narrows the list to a topic; `?archived=` (boolean) lists the sessions the
inactivity sweep has hidden (`[sessions] archive_after_days`, default 7;
a turn on an archived session unarchives it). Every session records its
origin (`SessionOrigin`: `direct`, `schedule_run`, `workflow_worker`,
`delegation`, `memory_curation`).
Selecting an entry resumes it (`/conversations/{id}`, or
`/conversations/{id}/surfaces/{surface_id}` with a surface open).

## Topics

A topic is optional shared context — memory, knowledge base, attached
workspaces, configuration — for the sessions started in it. A session
started without one runs in the general scope: general memory, the general
knowledge base, no inherited files or context from any topic, and no
`topic_id` on the wire. `GET /api/topics` never lists the general scope,
and it cannot be opened or deleted. Schedules can run in the general scope:
a schedule created without a topic resolves to the general scope.
A topic's `slug` is fixed when it is created and names the directory that
holds its memory, files and configuration; renaming the topic keeps the
`slug`, so take a topic's directory from `slug`, never from its `name`.

A session without a topic sees a built-in orientation element at every
turn. It identifies the general scope and the session's scratch directory
(`scratch/general/sessions/<session_id>` under the data root). A session
in a topic sees a workspace's working directory instead only when an
attached workspace is trusted, grants read or write, and is the session's
active workspace or, when none is active, the topic's default
(`turn/workspace.rs`);
otherwise it works in scratch, attached workspaces or not;
the scratch layout for topic sessions is
`scratch/topics/<topic>/sessions/<session_id>`.

## Attach, trust or detach a workspace

Use the topic UUID and the attachment UUID returned in `id`. Requests
with a body send JSON.

| Request | Body | Result |
|---|---|---|
| `GET /api/topics/{topic_id}/workspaces` | None | `{workspaces: [...]}` |
| `POST /api/topics/{topic_id}/workspaces` | `{"path":"/path/to/workspace"}` | 201 and the new attachment |
| `PUT /api/topics/{topic_id}/workspaces/{workspace_id}/trust` | `{"is_trusted":true}` to trust, `{"is_trusted":false}` to revoke | Updated attachment |
| `DELETE /api/topics/{topic_id}/workspaces/{workspace_id}` | None | 204. Removes the attachment; the files stay on disk. |

The path must exist on the gateway host and is canonicalised. Use an
absolute path. The attach request also accepts `label`, `set_as_default`
(default false), `active_session_id` (a session in the same topic),
and `permissions` (default `["read","write"]`; use `["read"]` to disallow
writes). Set `set_as_default: true` to make the attachment the topic's
default.

Attaching a folder trusts it: the file tools can work in it from the
agent's next call, a running turn included, and its workspace guidance
applies from the next turn. An untrusted attachment grants no file access
and contributes no `AGENTS.md`. Revoking trust applies from the next turn: a
turn already running keeps the folder for its file tools until it ends,
while its sandboxed commands lose it at once. A read-only attachment still
blocks writes where it governs the path. A deeper trusted writable attachment can grant writes inside
its own root. Revocation keeps the access mode and attachment. Detach
clears active references to it. Later turns use the remaining default
attachment if eligible, or session scratch
if none is eligible. A running turn whose working attachment is revoked or
detached has its next sandboxed command refused.

## Start a conversation with a chosen agent

The composer of a new session offers the
shipped default (`gateway`, **Swage default**) and authored definitions visible
in the selected scope. General-scope definitions shadow global definitions
with the same id in sessions without a topic. Choose the agent before sending
the first message or attaching a text file or folder. Either action creates
the conversation with the selected `agent_id` and opens it.

The picker queries `GET /api/topics/{topicId}/agent-definitions`, or
`GET /api/agent-definitions` for the general scope. The `agent_id` field of
`CreateConversationRequest` carries the selection; omitting it uses the
default. Every conversation read (`ConversationResponse`,
`ConversationSummary`, `ConversationDetail`) carries the `agent_id` the
session runs under. See
[Agents and permissions — Effective agent registry](agents-and-permissions.md#effective-agent-registry)
for what the registry contains and how definitions shadow.
