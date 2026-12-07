---
description: End-to-end walkthrough of a first session — starting a session with or without a topic, optionally attaching and trusting a workspace, and choosing the agent it runs under
---

# First session

The [README](../README.md) covers building, starting, and configuring the
gateway. Once it is running with at least one provider configured, the web
UI is where the first session begins. A first session needs nothing else —
a topic, a workspace attached to it, and trust in that workspace are
optional steps that give agents their own memory, file access and project
guidance, but a conversation can start without any of them.

## Start a conversation

1. Configure a provider and choose its default model in
   [Provider setup](interfaces-and-tooling.md#provider-setup).
2. Open the web UI. In **New session**, leave the topic at
   **No topic — general assistant** and keep **Swage default** selected.
   Click **Start** to open the draft composer.
3. Send “Use the shell to print your working directory.” The first send
   creates the conversation. If Swage asks to run `shell`, review the
   command and approve it. The reply can now tell you which directory the
   command ran in.

See [Sandboxing and approvals](../README.md#sandboxing-and-approvals) if
sandbox setup fails or you need to change the default approval rules.

## Find earlier sessions

Select **All sessions** in the top bar to return to the recent list.
See [Recent sessions](interfaces-and-tooling.md#recent-sessions) for
filters, grouping and archiving.

## Topics

A topic is optional shared context: its own memory and knowledge base, its
attached workspaces, and its configuration, applied to every session started
in it. A session started without one is a fully usable general assistant in
the general scope — general memory, the general knowledge base, the ordinary
granted tools — and inherits nothing from any topic, least of all the last
one used. The general scope is not a topic: it is never listed, and cannot
be opened or deleted. Schedules can run in the general scope: a schedule
created without a topic resolves to the general scope.

A session without a topic receives a built-in orientation at every turn,
describing the general scope and the session's scratch working directory. A session in a topic whose trusted workspace is
active, or set as the topic's default, works in that workspace instead;
otherwise it keeps its scratch directory.

The top bar names the session's topic (or **General**). Clicking a topic's
name opens its settings page, where its description, workspaces, default
surfaces, tags and sessions are managed; every topic is also listed in the
**Settings** sections.

## Attach a workspace

Open the topic's settings — click its name in the top bar, or choose it
under **Settings** — and click the **Workspaces** tab.

The workspaces section shows an empty list and a path field. Type the
path to the repository directory you want this topic to work with — for
example, the project you want agents to know about. The gateway
canonicalises the path, so a relative path resolves against the gateway
process's working directory; an absolute path is the safer choice.

**Allow file changes** is selected by default. Leave it selected for coding,
or clear it for a repository the agent should only read. An API attach also
grants file changes when the request omits `permissions`. Select **Trust this
workspace** if you want to grant that access immediately, then click
**Attach workspace**. Once trusted, the first attachment becomes the working
folder for conversations without an explicit workspace selection.

The attachment appears in the list, showing the directory path and a trust
indicator and configured read/write access. Unless you selected trust
during attachment, the workspace is untrusted; its configured permissions
activate only when it is trusted. An untrusted attachment grants no file
access or load its `AGENTS.md`. A read-only attachment still blocks
writes unless a more specific trusted writable attachment governs the
path. A remembered answer cannot override the read-only restriction.

## Trust the workspace

Workspaces start untrusted unless you choose trust during attachment.
An untrusted workspace contributes no file access grants and no guidance. Its
`AGENTS.md` is not read into agent context until the workspace is trusted.

Click **Trust workspace** on an untrusted attachment row. Its configured
file permissions become active: the workspace's `AGENTS.md` is folded into
agent context for sessions in this topic. If the repository
carries project-specific instructions or conventions in that file, agents
will read them alongside the global guidance in `~/.swage/AGENTS.md`.

[Agents and permissions](agents-and-permissions.md#operator-guidance-agentsmd)
explains how workspace guidance layers into the full instruction chain and
what happens when multiple workspaces are attached.

## Revoke trust or detach

Trust is reversible. **Revoke trust** marks the workspace untrusted — its
file grants and guidance drop out of future turns
without removing the attachment itself. **Detach** removes the workspace from the
topic entirely, without touching the directory. You can detach the
workspace sessions are working in: their next turns work in the topic's
remaining default workspace, or in their scratch directory if there is
none, and no other attachment becomes the default on its own. A turn
already working in that directory has its next sandboxed command refused.

## Choose an agent

The agent picker appears on the front door's **New session** control and
in the draft composer's toolbar. It lists **Swage default** and the authored
definitions visible in the selected scope. In a session without a topic,
general-scope definitions hide global definitions with the same id.

Choose the agent before you send the first message or attach a text file or
folder. Either action creates the conversation with the selected agent and
opens it. The conversation shows which agent it runs under. Images stay
in the draft until you send. **+ New topic** creates a topic before you
start a session.

If only the shipped default is available (a fresh install with no
operator-authored definitions), the picker has one entry and the choice is
automatic.

**+ New** in the conversation list or the channel's session bar opens a draft
in the same scope.

[Agents and permissions](agents-and-permissions.md#what-agents-are-available)
covers what the registry contains and how topic-scoped definitions shadow
global ones.
