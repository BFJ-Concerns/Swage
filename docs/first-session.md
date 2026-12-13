---
description: End-to-end walkthrough of a first session — starting a session with or without a topic, optionally attaching a workspace, and choosing the agent it runs under
---

# First session

The [README](../README.md) covers building, starting, and configuring the
gateway. Once it is running with at least one provider configured, the web
UI is where the first session begins. A first session needs nothing else —
a topic and a workspace attached to it are optional steps that give agents
their own memory, file access and project guidance, but a conversation can
start without either.

## Start a conversation

1. Configure a provider and choose its default model in
   [Provider setup](interfaces-and-tooling.md#provider-setup).
2. Open the web UI. It opens on **Sessions** with a new session ready:
   leave **Topic** at **General (no topic)** above the page, and keep
   **Assistant** as the agent in the composer.
3. Send “Use the shell to print your working directory.” The first send
   creates the conversation. If Swage asks to run `shell`, review the
   command and approve it. The reply can now tell you which directory the
   command ran in.

See [Sandboxing and approvals](../README.md#sandboxing-and-approvals) if
sandbox setup fails or you need to change the default approval rules.

While Swage prepares a reply, the conversation shows the elapsed time
and says when Swage is summarising its history. If the provider sends
readable reasoning, **Thinking…** opens as it arrives. When the answer
starts or a tool runs, the section folds. Open the tool results and select
a **Reasoning** entry to read it again. Where there are no calls, open
**Reasoning** directly. Saved conversations keep these entries too.
Some providers send only a summary or no readable reasoning at all.

When the provider names a tool before it finishes writing the arguments,
open **Preparing** to see the arguments so far and follow them as they
arrive. Close it to stop receiving fragments. **Running** names the
active tool and shows its elapsed time even with the results folded.
**Ran** lists completed calls. Open the row for arguments and results.

## Find earlier sessions

**Sessions**, at the top of the bar on the left, lists every session
beside the one that is open. See
[Recent sessions](interfaces-and-tooling.md#recent-sessions) for filters,
grouping and archiving.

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

The line above a session names its topic (or **General**). Clicking a
topic's name opens its settings, where its name, description, folders,
default surfaces, tags and sessions are managed; every topic is also listed
under **Topics** in **Settings**. Renaming a topic changes only the name people
see: its memory, files and configuration stay in the directory it was given
when it was created.

## Attach a workspace

A workspace is attached to a topic. If you have none yet, start a new
session and choose **New topic…** in its **Topic** list, or choose **New
topic** under **Topics** in **Settings**, and give it a name.

Open the topic's settings — click its name above a session in it, or choose
it under **Settings** — and choose **Folders**.

The workspaces section shows an empty list and a path field. Type the
path to the repository directory you want this topic to work with — for
example, the project you want agents to know about. The gateway
canonicalises the path, so a relative path resolves against the gateway
process's working directory; an absolute path is the safer choice.

**Allow file changes** is selected by default. Leave it selected for coding,
or clear it for a repository the agent should only read. An API attach also
grants file changes when the request omits `permissions`. Click **Attach
workspace**. The first folder you attach to a topic becomes the working
folder for conversations without an explicit workspace selection.

Attaching a folder trusts it. The attachment appears in the list, showing
the directory path, a trust indicator and its configured read/write access.
The agent's file tools can work in the folder from its next call, a turn
already running included, and the folder's `AGENTS.md` is folded into agent
context from the next turn. If the repository carries project-specific
instructions or conventions in that file, agents read them alongside the
global guidance in `~/.swage/AGENTS.md`.

A read-only attachment still blocks writes unless a more specific trusted
writable attachment governs the path. A remembered answer cannot override
the read-only restriction.

[Agents and permissions](agents-and-permissions.md#operator-guidance-agentsmd)
explains how workspace guidance layers into the full instruction chain and
what happens when multiple workspaces are attached.

## Revoke trust or detach

Trust is reversible. **Revoke trust** marks the workspace untrusted without
removing the attachment: from the next turn the topic's agents get no file
access to it and its `AGENTS.md` is no longer read. A turn already running
when you revoke keeps the folder for its file tools until it ends, but its
sandboxed commands lose it at once. **Trust workspace** on an untrusted row
restores the configured access.

**Detach** removes the workspace from the topic entirely, without touching
the directory. You can detach the workspace sessions are working in: their
next turns work in the topic's remaining default workspace, or in their
scratch directory if there is none, and no other attachment becomes the
default on its own. A turn already working in a folder you detach, or whose
trust you revoke, has its next sandboxed command refused.

## Choose an agent

Choose the starting agent under **Settings → Agents** in the general scope. The agent picker in the composer lets you choose a different agent for this session. It lists **Assistant** and the authored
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

**+ New conversation** in the conversation list, or **+ New** in the
channel's session bar, opens a draft in the same scope.

[Agents and permissions](agents-and-permissions.md#what-agents-are-available)
covers what the registry contains and how topic-scoped definitions shadow
global ones.
