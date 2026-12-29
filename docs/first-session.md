---
description: End-to-end walkthrough of a first session — starting a session with or without a topic, optionally attaching a workspace, and choosing the agent it runs under
---

# First session

The [README](../README.md) covers building, starting, and configuring the
gateway. Once it is running with at least one provider configured, the web
UI is where the first session begins. A conversation needs nothing more than
that. Two optional steps give its agent more to work with:

- A **topic** groups conversations that belong together, with a memory,
  knowledge base and settings of their own.
- A **workspace** is a folder on the gateway's machine that you attach to a
  topic so that its agents can work in it. Settings lists a topic's
  workspaces under **Folders**.

## Start a conversation

1. Open the web UI. On a new install, [choose how agents
   run](../README.md#choose-how-agents-run). If you're unsure, keep **Only
   what you gave it** and press **Use this**.
2. Configure a provider and choose its default model in
   [Provider setup](interfaces-and-tooling.md#provider-setup).
3. Swage opens on **Sessions** with a new session ready:
   leave **Topic** at **General (default)** above the page, and keep
   **Assistant** as the agent in the composer. To run the conversation
   under another agent, choose it now: see [Choose an
   agent](#choose-an-agent). **Permissions**, beside the topic, says how the
   agent will run and lets you choose differently for this session.
4. Send “Use the shell to print your working directory.” The first send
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

The answer appears as the model writes it. Swage masks registered values
in the reply and reasoning as they arrive. See [what gets
masked](interfaces-and-tooling.md#secret-manager-and-backends) for exceptions,
including values shorter than four characters.

When the provider names a tool before it finishes writing the arguments,
open **Preparing** to see the arguments so far and follow them as they
arrive. Close it to stop receiving fragments. **Running** names the
active tool and shows its elapsed time even with the results folded.
**Ran** lists completed calls. Open the row for arguments and results.

## Find earlier sessions

**Sessions**, at the top of the bar on the left, lists recent sessions
beside the one that is open. A session nobody has spoken in for seven days
(by default) leaves the list: choose **Show archived** to find it. It stays
in the list while an automated session it started is still there.
Sessions started by a schedule or a workflow are folded under what started
them. See
[Recent sessions](interfaces-and-tooling.md#recent-sessions) for filters,
grouping and archiving.

## Topics

Each topic has its own memory, knowledge base, folders and settings.
**General** is the default for sessions and schedules started without
choosing another topic. You can rename it, but you cannot delete it.

General's memory reaches every topic. A conversation in any topic is given
the profile kept in General's memory and an index of General's memory
entries beside its own topic's; it sees no other topic's memory. Keep what
is true wherever you work, such as how you like answers written, in
General, and what belongs to one project in that project's topic.

Click the topic name above a session or open **Settings → Topics** and
choose the topic. You can edit its name and description, choose a starting
agent, manage folders, default surfaces and tags, browse its sessions and
adjust its security settings. Renaming a topic keeps its files in place.

Deleting a topic stops the work running in it and deletes its sessions with
their messages and surfaces, its schedules and the session folders Swage made.
It leaves your attached folders alone, and surfaces saved to the library stay
there. The topic's settings, local agents and memory stay under
`topics/<slug>` in the Swage data folder. The slug is the **Name in
addresses** in the topic’s settings. Swage lists the folders it kept,
including files from schedules or earlier work under
`scratch/topics/<slug>/sessions`. Creating another topic with the same name
gives it a fresh folder.

## Attach a workspace

For the default topic, open **Settings → Topics → General → Folders**.
An attached folder is available to all sessions in that topic. To keep
a project separate, choose **New topic** in Settings, give it a name and
open its **Folders** tab.

The tab shows an empty list and a folder field. Click
**Browse folders…** to find the directory you want this topic to work with —
for example, the project you want agents to know about — or type its full
path. Browsing shows the folders of the machine the gateway runs on, in the
desktop app as in a browser, since that is where the agents work. It opens
at the path in the field, or in the home directory of the account the
gateway runs as, and leaves hidden folders out until you choose **Show
hidden folders**. It lists any folder that account can read, to anyone who
can use the gateway, and never the files in one.

**Agents may change files in it** is selected by default. Leave it selected
for coding, or clear it to prevent writes by file tools and sandboxed
commands. **Commands running without the sandbox can still write here**,
including under **No limits**. Check the session's **Permissions** before
you rely on this restriction.

Click **Attach folder**. The first folder you attach to a topic becomes the working
folder for conversations without an explicit workspace selection, and its row
is marked **the working folder**. To make another folder the working one, ask
an agent to attach it as the topic's default, detaching it first if it is
already attached. Until a trusted working folder is available, tools work in
the session's own scratch directory.

If you move or rename an attached folder, Swage never makes a new one in
its place. The next message you send brings a notice in the conversation
that the folder is no longer at its path, and the agent is told too. Where it
was the working folder, tools use the session's scratch directory until it is
found. Put the folder back and your next message uses it again, or
[say where it is now](interfaces-and-tooling.md#workspace-relinking).

Agents have the folder you attached and not wherever its path is later made
to lead. If the folder, or one above it, is replaced by a link to somewhere
else, the notice says where the path leads now, and the attachment gives
agents no access there until you accept that place in the topic's **Folders**
tab, or approve an agent that asks to use it. An agent working on a schedule
asks you too, and goes on without the folder until you answer.

A folder that agents may only read stays read-only at the place its path leads
to, before you accept that place and after. So if you move a project with such
a folder inside it, leave a link and accept the project's new place, agents can
change the project's files and still not that folder's. Without a link Swage
cannot tell where the folder went: give the folder its new path under
**Folders** as well.

Attaching a folder trusts it. The attachment appears in the list, showing
the directory path, a trust indicator and its configured read/write access.
The agent's file tools can work in the folder from its next call, a turn
already running included, and the folder's `AGENTS.md` is folded into agent
context from the next turn. If the repository carries project-specific
instructions or conventions in that file, agents read them alongside the
global guidance in `~/.swage/AGENTS.md`.

A read-only attachment still blocks writes unless a more specific trusted
writable attachment governs the path. A remembered answer cannot override the
read-only restriction, and neither can handing the work on: an agent given
work in a folder has there what the nearest attached folder gives, in its
sandboxed commands and file tools, whoever handed it the work.

[Agents and permissions](agents-and-permissions.md#operator-guidance-agentsmd)
explains how workspace guidance layers into the full instruction chain and
what happens when multiple workspaces are attached.

## Stop trusting or detach

Trust is reversible. **Stop trusting** marks the workspace untrusted without
removing the attachment. File tools and sandboxed commands lose that access
at their next call, including in a running turn. The next turn also stops
reading the folder's `AGENTS.md`. **Trust** on an untrusted row
restores the configured access.

**Detach** removes the workspace from the topic entirely, without touching the
directory. You can detach the workspace sessions are working in: their next
turns work in the topic's remaining default workspace, or in their scratch
directory if there is none, and no other attachment becomes the default on its
own. Detaching a folder or stopping trust removes the access that attachment
gave. A parent folder you trust or a separate permission you gave in answer
to a question may still cover it. If that leaves only read access, sandboxed
commands can still run there and read files, but cannot write to them.
Without read access to the working folder, the next sandboxed command is
refused. File tools ask for access if they need the folder again.

## Choose an agent

Choose the installation default under **Settings → Agents**. To override it for
General alone, open **Settings → Topics → General → Agents**. The agent picker
in the composer lets you choose a different agent for this session. It lists
**Assistant**, the agents you have set up for the whole installation, and the
ones that belong to the chosen topic, or to General where you chose none. An
agent of the topic's own, or General's, takes the place of an installation-wide
one with the same id.

Choose the agent before you send the first message, or before you attach
files or a folder in the composer as material for the conversation (which
is not the same as attaching a workspace folder in Settings). Either action
creates the conversation with the selected agent and opens it. To use
another agent once a conversation has started, choose **New session** at the
top of the Sessions list, which opens a draft in the same topic, and choose the
agent there. The conversation shows which agent it runs under. Images stay in
the draft until you send. To start in a topic that does not exist yet,
choose **New topic…** in the draft's topic menu.

If only the shipped default is available (a fresh install with no
operator-authored definitions), the picker has one entry and the choice is
automatic.

[Agents and permissions](agents-and-permissions.md#what-agents-are-available)
covers what the registry contains and how topic-scoped definitions shadow
global ones.
