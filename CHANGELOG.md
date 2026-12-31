# Changelog

All notable changes to Swage are documented in this file.

## Unreleased

## 0.5.0

### Before upgrading

- **Check who can use stored logins.** Before upgrading, pause any jobs in **Schedules** that should not have access to your logins. Programs run by an agent can now fetch a password, token, SSH key or current one-time code by name for any login with global scope (excluding website-only logins and Swage's own provider, channel, device and plugin credentials). Logins carried from 0.4.0 have no agent restriction; **Only what you gave it** asks first, while **No limits** and skipping questions bypass even **Ask me before an agent uses it**. After upgrading, open **Settings → Logins**, choose **Change → Only these agents** on each private login, select who may use it, save, rename any duplicates, and resume your schedules (use **Run now** or **Run again** for any missed runs).
- **Check which agents may run administrator commands.** The default `*` tool rule now includes `administrator_command`. Under **No limits** or with questions skipped, an agent can use it without asking, including in unattended work. To withhold it everywhere, add `administrator_command` to **Settings → Tools → Tool deny rules** before upgrading. Any host running administrator commands (including over SSH) must run Linux or macOS with a trusted Python 3.9 or later at `/usr/bin/python3` and an account able to run Python with `sudo`.
- **Check the wildcard in Settings → Tools → Tool allow rules.** The default `*` now includes seven tools that 0.4.0 required you to name explicitly: `security_settings`, `settings`, `channel`, `turn_graph`, `secret`, `conversation_turn` and `pending_question`. Before upgrading, add any you want to withhold to **Tool deny rules**.
- **Check agents with a limited set of tools.** In **Settings → Agents**, an `allow` list (even an empty one) now sets an agent's starting tools rather than a hard ceiling. **Only what you gave it** asks before adding another tool, whereas the other modes or skipped questions can grant another tool without asking. Before upgrading, place any tool an agent must never use in its `tool_permissions.deny` or in **Settings → Tools → Tool deny rules**.
- **Check agents kept from running commands.** Denying `shell` alone does not block the new `shell_read_only` or `shell_list_only` tools (which replace `file_search` and `file_list`). On Linux with Landlock, both can run installed programs and read system files such as those in `/usr` and `/etc`. Add both to your deny list before upgrading if you want to withhold them. Existing rules for `file_search` and `file_list` still apply, and granting `file_read`, `file_write` or `file_edit` also grants the new shells unless denied.
- **Check access to your home folder.** In **Settings → Security → Allowed without asking**, write access to your home folder now covers only top-level files and dot-folders, not personal folders such as `Documents`. If a job relies on a personal folder, attach it under **Settings → Topics → Folders** or allow it when asked.
- **Check saved instructions that pass `~/` to file tools.** On the gateway, `~/` now resolves to the home folder rather than a folder named `~` in the working directory. Check the working directory for files written under `~/` in 0.4.0, use `./~/` to keep referencing that folder, or pass an absolute path from `/` if `HOME` is unset, a `~` entry exists in the working directory, or you are writing to a paired device.
- **Check conversations and configs that use Read-only.** Sessions using **Read-only** and `permission_preset = "read_only"` in `config.toml` become **Only what you gave it** with **Ask me before it changes anything** ticked, meaning a change Swage previously refused can now proceed if you approve it.
- **Check unattended work against Settings → Security → Approval prompts** (including topic overrides and `require_approval` in agent files). Schedules, workflow workers and unattended API turns that need approval for a tool now leave the question with you and continue without the call; a scheduled script can fail if it lacks permission. Check **Schedules → Show runs** after upgrading.
- **If you configured a Judge model, check which files and sites your agents need.** Swage no longer sends permission requests to a built-in model; an existing `[judge]` config entry still loads with no effect. File approvals now ask you, and the network proxy refuses unlisted sites unless requested. To delegate these decisions, enable a plugin offering `judge` and select it in **Settings → Turn graph**.
- **Copy any retired skills you want to keep before starting the new version.** Swage replaces `generated/shipped-skills` at startup and no longer ships `assembly`, `commission`, `maestro`, `shakedown` or `project-docs`. Before upgrading, copy any folders you still need from `generated/shipped-skills` into `skills` in your data directory (`~/.swage` or `SWAGE_HOME`), comparing with any existing local copy first. For Assembly, also copy `maestro`, `shakedown` and `project-docs`. After upgrading, check **Settings → Skills** (local copies are enabled by default, and earlier folder permissions do not carry over to the copy).
- **Check `CLAUDE_CONFIG_DIR` in the environment that starts Swage.** If set, Swage now passes it through to Claude Code; confirm it points to the sign-in and settings you expect, as conversations stored in the default folder under 0.4.0 may start afresh.
- **Check Settings → Channels → Linked chats if you changed Telegram bots.** A chat linked through an older bot can no longer receive replies or scheduled output through a new bot. Re-link the chat with a new `/link` code and update affected schedules under **Where its output goes**.
- **Check plugins, hooks and skills that match surface or workflow tool calls.** Surface work now uses `surface_read`, `surface_write` and `surface_library` (the last two taking `action`), and workflow work now uses `workflow_run`, `workflow_scripts`, `workflow_inspect` and `workflow_control`. Update hooks that watch only `surface` or the older workflow tool names. Existing calls, tool lists and rules keep working; to grant cross-topic workflow access or let an agent answer workflow questions, name `workflow` or `workflow_question` (neither is included in `*`).
- **Update API and approval clients:**
  - `GET /api/settings` no longer returns `judge`, and `PUT /api/settings` refuses requests that include it.
  - `POST /api/operator/agent-definitions` now returns `409` when the agent ID already exists in the same scope; use `PUT /api/operator/agent-definitions/{agent_id}` with the full definition (including `topic_id` for a topic agent, noting omitted optional fields are cleared).
  - `POST /api/turn-graph/revisions` and `POST /api/turn-graph/revisions/{revision}/activate` now require `replaces` set to the `active` revision from `GET /api/turn-graph`; on `409`, reread the graph before retrying.
  - `POST /api/browser-pages/{id}/close` now returns `200` with a JSON body instead of `204`; show a warning when `agent_pictures_withheld` is `true`.
  - Clients displaying approval questions must handle the `tool_version` subject and `administrator_command` resource, display the original request when no wider choice is selected, and omit `alternative` unless the person chooses a wider remembered approval.

### Removals and replacements

- Swage no longer ships the out-of-date `assembly`, `commission`, `maestro`, `shakedown` and `project-docs` skills. `research`, `email` and `workflow-authoring` remain.
- **Read-only** is replaced by the **Ask me before it changes anything** toggle beside **Permissions** (and in **Settings → Security**), which requires approval for any action that can change something even under **No limits** or skipped questions.
- The **Workspace** and **Unrestricted** presets are renamed to **Only what you gave it** and **No limits**.
- `file_search` and `file_list` are replaced by `shell_read_only` and `shell_list_only`.
- Built-in model-based permission judgement (`[judge]`) is removed in favour of choosing a `judge` plugin in **Settings → Turn graph**.
- Website passwords and unread secrets have moved from **Settings → Security** to **Settings → Logins**.

### Permissions, security and administrator commands

- **Four ways for agents to run:** choose **Only what you gave it**, **Gets what it needs**, **No limits, but asks about the short list** or **No limits** in **Settings → Security**, topic security settings, or **Permissions** before a new session even starts. A fresh installation asks once how agents should run and saves your choice.
- **What waits for your yes:** a short list in **Settings → Security → What waits for your yes** controls what always asks for permission (including administrator rights, private keys, stored logins, Swage's own data, and running outside Swage's limits). You can add or remove folders, websites or local services yourself or by asking an agent. You can also ask an agent to run a conversation more freely or more strictly.
- **Administrator commands (`administrator_command`):** agents can run commands with `sudo` on the gateway or over SSH outside Swage's sandbox, with per-call, exact-command/script-version or host-wide approval (schedules can ask for several hosts together). Commands have no default timeout; **Stop** cancels preparation or begins termination (up to 15 minutes before forcing stop) and reports incomplete output or lost contact.
- **Simpler, non-blocking approvals:**
  - Answer permission questions in words (typed, spoken, or from a linked chat) as well as with buttons; only you can allow a question, while an agent can report or refuse one.
  - Send new messages while a question waits without blocking the conversation, and answer pending questions even after a gateway restart.
  - A call needing both tool approval and an extra resource asks once, stating all access and its duration; approvals can be scoped to a schedule, task or agent, and **Allow after all** lets you reverse a refusal.
  - Questions show proposed edits to schedules, workflows, agents and tasks in full and refuse outdated edits if the target changed meanwhile.
- **Limits follow the work:** delegated helpers, schedules, workflows and messaged conversations inherit all of the originating agent's limits (not just its permission preset), and recovery exports preserve session permissions and schedule limits. Trust in a skill now persists across edits to the skill's files until forgotten in **Settings → Security**.
- **Safety net for model and voice changes:** when an agent changes the default model, your current conversation's or linked chat's model, voice settings, or the active provider's address/key/model, Swage asks whether to keep the change and reverts it automatically if you decline or do not answer within ten minutes.
- **Live revocation and stricter enforcement:** detaching, untrusting or forgetting a folder or remembered approval now takes effect immediately for turns already under way (including file tools, delegated workers, Codex and Antigravity). Sandboxed writes to hidden private folders such as `~/.ssh` now fail instead of silently discarding data, and a remembered `shell` approval no longer grants Codex or Antigravity permission to run outside its sandbox.
- **Model-facing text:** refusal messages and tool descriptions now tell the model what resource a call lacked and how to name it, to continue other work while waiting without repeating the call, to inform the person as a statement rather than a question, not to suggest a looser permission setting to get past a refusal, and that relinking a folder or changing model or voice settings waits for confirmation. When Swage recognises a sandbox refusal for a folder, host or local socket, the tool result tells the model what was lacked and how to request it.

### Logins and stored secrets

- **Unified login management:** add, edit, revoke, restore or remove passwords, tokens, SSH keys and one-time-code keys (`totp_secret`) in **Settings → Logins**, with per-agent access lists and expiry dates. Stored `totp_secret` values are now computed and typed as the current one-time code rather than the raw secret key.
- **Store logins outside the transcript:** an agent can request a login in a conversation, opening a private entry box that stores the secret outside the messages (also available via **Session actions → Add a login**). You can configure external password-manager commands under **Settings → Logins** or `[logins]` in `config.toml`.
- **Programs fetch logins by name:** local shell commands and Python (`swage.shell`) can fetch permitted global logins with `swage-login "<name>"` (requesting permission via `needs` where required).
- **Stronger secret masking:** masking (for values of four characters or more) now holds across revoked or replaced secrets until Swage stops, across renewed Codex tokens and `CODEX_ACCESS_TOKEN`, across truncation boundaries in tool/Python/file/search/program error output, in branch previews and search passages, in plugin progress messages and reply diffs, in schedule checks, and in fetched web pages (which no longer insert line wraps that could split a secret).
- **Model-facing text:** the `login`, `browser`, `shell` and `secret` tool descriptions tell the model to ask for a stored login when a password, token or key suffices, to hand the browser page over when the site needs the person present, how to fetch a login with `swage-login` and name it in `needs`, and that someone using voice or a linked chat must open Swage to enter a new login.

### Tools, skills and files

- **Bundled ripgrep and looking shells:** Swage now bundles ripgrep (`rg`), available in local commands with nothing to install. `shell_read_only` searches file contents and `shell_list_only` lists filenames without reading files; both can read saved conversation tool results without changing files or reaching the network, with built-in handling where Linux Landlock is unavailable.
- **Email skill:** switch on the `email` skill in **Settings → Skills** to ask an agent to find, read or send mail via Himalaya 3 or webmail (so far tried only with test mail servers).
- **Cleaner tool offers and shorter descriptions:** tools that cannot work on your machine (web search without a provider, Python without Python, browser tools without a browser) are no longer offered. Tool descriptions are shorter, telling the model what each tool is for and to request full operation details when needed; the `shell_read_only`, `shell_list_only` and file-tool descriptions tell the model what each shell can and cannot access and how `~/` paths are resolved.
- **Conversation search:** search results now identify matches by a conversation's opening words (or session-list preview), let agents open matching passages inside long tool results, include tool explanations and failures, skip earlier search results and branched copies, and respond to **Stop**.

### Conversations, providers and installed programs

- **Installed-program visibility and setup:** actions Codex and Antigravity take themselves (commands, file edits) now appear in the conversation with their results, and the turn inspector reports what happened to their requests. Codex provider rows show what turns are billed to (ChatGPT plan, API key or cloud account), while Antigravity rows no longer label every Google sign-in a plan. Claude Code supports **Use what the program is set up with** in **Settings → Providers** and respects `CLAUDE_CONFIG_DIR`.
- **Installed-program reliability:** Claude Code and Antigravity can reuse conversations across upgrades and description changes, receive all messages queued while a turn ran, and stop retrying after a tool call is refused three times. Codex now receives earlier conversation tool calls when switching models or restarting, honours mid-conversation model switches, program/folder changes without a restart, single-turn effort choices, and pre/post-call plugin steps, preserves partial replies and token counts on **Stop**, and flags **Call completion unconfirmed** when a command's stop cannot be verified.
- **Provider key and error handling:** once a server refuses a key (including a bare 403 inside a reply or stream), Swage stops retrying that key for the rest of the turn across summaries, helpers, workflows and hooks, and distinguishes feature refusals from bad keys. Provider rows keep replies paired with the active address and key, avoid showing raw HTML error pages inline (kept under **Full error**), stop after two refused instruction layouts, and show only the current sign-in attempt.
- **Message and queue polish:** the first message of a new session always goes to that session; **Stop** withdraws unsent messages even while a previous reply is stopping; **Try again** clears once a request succeeds; plugin-refused messages return to the message box with the plugin's reason across all open tabs; unsent-message notices name the session; the session-delete confirmation stays open while a reply runs; and long conversations take less disk space by deduplicating repeated context and plugin records.

### Schedules, linked chats and workflows

- **Schedules:** schedule scripts can declare extra folders, sites or local services under **What it needs**; the **Schedules** page shows the full check (model, criteria and files), explains UTC cron timing with a local-time example, and distinguishes manual, clock and agent-started runs. Due jobs are recorded before consuming their scheduled time, edits detect conflicts, **Send again** verifies destinations before retrying, and **Activity** surfaces missed, uncertain and partial deliveries.
- **Linked chats (Telegram):** replies to ordinary Telegram messages (such as "undo that") reach the agent even while a permission question is open; **Reply** targets only the replied-to question across multi-part messages and lost receipts; bot token changes take effect without a restart; **Settings → Channels** updates live; and unconfirmed Telegram deliveries are reported clearly (HTTP 202 with `delivered_to`, `uncertain_to` and `failed_to`).
- **Workflows:** workflow runs show their workers and returned results while still running, list pending questions in **Activity** under **Waiting on you** in first-asked order, identify runs and workers by workflow name and input rather than raw IDs, and allow **Cancel run** on interrupted runs. Resumed workflows keep completed turns, worker briefings and answer order without hanging, cancelled parent workflows stop child workflows, and four dedicated workflow tools (`workflow_run`, `workflow_scripts`, `workflow_inspect`, `workflow_control`) replace the single tool. The four workflow tools and the Workflow Authoring skill tell the model which views and arguments match its granted permissions and that a script asking by event validates its own answers.

### Plugins, settings and surfaces

- **Plugin visibility and safety:** the context panel shows which plugin placed each hook, which tool calls hooks refused, which elements a context composer left out, and whole-reply diffs in wrapper order. Plugin installs verify that the copied package and shown changes still match what you approved, show who serves each browser control and reply button, and fall back to Swage's own **Copy message** or **Download transcript** when a plugin is off or fails.
- **Concurrent-safe settings:** saving **Settings → Turn graph**, **Settings → Tools** (including bundle renames), **Settings → Providers**, **Settings → Security**, provider call wrappers and plugin settings preserves concurrent edits, distinguishes running security rules from changes awaiting a restart, and records values fixed in place by plugin-settings saves. The `turn_graph`, `security_settings` and plugin tool descriptions tell the model how to avoid overwriting concurrent edits, which security checks are active versus awaiting a restart, and when a plugin install or wrapper save needs another look.
- **Surfaces:** deleting a module or note offers **Undo** in place; editing Library tags preserves concurrent edits; and three surface tools (`surface_read`, `surface_write`, `surface_library`) cover opening, editing and Library work, with descriptions telling the model what a library save carries and where a removed item's identifier comes from.

### Browser

- Configure **Sites the browser opens without asking** directly in **Settings → Security** or topic security settings (with bracketed IPv6 addresses).
- Touches on busy pages land where you tap, typing stays in the intended field across auto-focus moves, unnamed fields (such as multi-box codes) are numbered, corrected addresses clear old failure banners while loading, private addresses are checked before asking, expired pages close their windows, and message boxes work across separate windows and long approval waits.
- Browser responses tell the model how to hand over a page when a site is unknown or refused, how a person can close a stuck page without repeating an action, and when private typing withholds screenshots until the page closes.

### Cryptography exceptions

- The desktop app's connection to its gateway uses its built-in browser engine's TLS. Programs Swage runs, including Git, SSH, the agent's browser, Codex and plugin processes, use their own cryptography. These connections remain outside Swage's post-quantum preference.

## 0.4.0

### Before upgrading

- **Check schedules whose agent you have deleted.** These schedules now stop
  instead of running with potentially greater permissions. Restore the agent
  where it was deleted, or recreate the schedule with another agent whose
  permissions you have checked. The **Schedules** page identifies affected
  schedules, with one exception. If a topic's agent was deleted through a
  conversation that has since been deleted, a global agent with the same ID
  may still take its place. Check the topic and agent of each such schedule
  against **Settings → Agents**. Pause or delete the schedule if the agent
  shown is the wrong one.
- **Check the last line of your schedule scripts.** To suppress waking the
  agent, `{"wakeAgent": false}` must occupy the line on its own. Move any
  other fields to an earlier line, or the agent will wake on every run.
- **Review tool deny rules** in Settings, configuration files, agent
  definitions and task definitions. A bundle name now denies every tool in
  that bundle, even if another rule allows it. A definition's own bundle
  takes precedence over one in Settings. If a tool shares the name, it is
  denied too.
- **Update clients that operate a website on a person's behalf.** `POST
  /api/browser-pages/{id}/input` now returns 200 with a body, including when
  the page refuses input. Read `stopped` for the reason, `done` for the
  number of complete inputs and `typed` for the Unicode code points accepted
  from a partially entered text. Send only the remaining text. Answer
  website messages using the `id` in the page view. Complete a sign-in with
  `POST /api/browser-pages/{id}/close` and `"finished": true` instead of
  approving the request. Close the site's message boxes and windows first.
- **Check plugins that wrap provider requests and replies.** OpenAI at its
  own address now defaults to the Responses API, as do compatible models
  that answer only there. Handle `input` and `output` alongside `messages`
  and `choices`, and `response.…` streaming events. Connection reports can
  also contain TLS versions `1.0` and `1.1` and a null `group`.
- **Update consumers of the operator usage API** to accept `null` for
  incomplete token counts, costs and totals. Use `known_input_tokens`,
  `known_output_tokens` and `known_cost_microcents` for the amounts
  accounted for. Schedule run counts include runs whose turn is missing.
- **Building from source now requires Perl and make.** On Debian and Ubuntu,
  install `build-essential` and `perl`.

### Removals and replacements

- Adding an OpenAI provider no longer requires choosing a separate OpenAI
  Responses provider type. Existing Responses providers keep their choice.
  You can still select the API under **More connection options**.
- The separate saved-key list has moved into the provider's API key control.
  Tool bundles have a searchable editor in place of JSON.

### Conversations and activity

- **Copy message** copies your message or a reply with its Markdown.
  **Session actions → Download transcript** saves the open thread as
  Markdown, PDF or plain text, optionally including reasoning, tool calls
  and subagent work.
- Agents with conversation access can search messages and tool results
  across topics, branches and archived conversations, then open the messages
  around a match. The tool explains literal matching, how to continue a
  search and which identifiers open the passage.
- Messages and pictures are recoverable after a refusal, interruption or
  lost connection. Swage checks whether a message is still arriving or
  queued before offering to send it again. A queued turn that cannot start
  no longer blocks later messages.
- Open a conversation started by a schedule, workflow, channel or another
  agent to see its work as it happens. Tool calls appear beneath their
  callers at every depth, elapsed times survive a reload and details you
  open stay open. Stops, permission changes and requested restarts have
  distinct explanations.
- You can continue a helper's conversation with its inherited model and
  working folder. Memory processing uses the conversation's model unless the
  memory curator has its own configured model. Stopping a memory pass leaves
  its messages for the next pass.
- Deleting a topic or session lists the folders left on disk. A new topic
  with the same name starts fresh. The topic tool tells the model to explain
  what will be deleted, where retained files will be and what happens to
  attached files before deletion.

### Costs and the record of a turn

- Open a finished turn's context to see its cost at the prices configured
  when it began, using the model the provider reports. Costs include related
  model calls, including work by helpers and plugins. Incomplete figures
  show a known minimum where available. Older turns and calls without a
  known price can show an unknown cost.
- **Model calls** includes schedule checks, delegated work and calls made
  for more than one conversation. It distinguishes a request that never left
  Swage from one that was interrupted, and lists a corrected request
  separately from the refusal that prompted it.
- The context panel shows what plugins and saved workflows changed in
  messages, requests, replies, tool calls and results, with the differences
  before and after. It also lists steps added to the turn. Experimental
  plugin selections remain hidden.

### Providers and settings

- Give models your own names, choose their default reasoning effort and see
  where Swage learnt what each model supports. The `default` and `light`
  entries under `[models]` in `config.toml` still take model keys.
- Swage checks which OpenAI API a model answers and can send small, recorded
  requests to establish support for images, tools and earlier reasoning.
  Checks run on first use or when you enable up to three models together.
  **Check again** reports failures and their causes. Your overrides take
  precedence. Models accessed through Codex, Antigravity, Claude Code or a
  plugin are exempt from automatic checks.
- Chat Completions models that accept only one opening system message can
  receive their instructions together. For servers that accept no system
  role, you can put the instructions in the first user message. The
  accompanying text tells the model that the blocks are its ordered system
  instructions, that the sender did not write them, that they apply to every
  reply and that they need no separate answer.
- OpenAI Responses reasoning summaries appear as they arrive and remain
  available afterwards. Google models reserve a zero reasoning budget for an
  explicit **Off** choice. The effort tool explains which levels are
  available, how unsupported levels are adjusted and when a choice switches
  reasoning on or off.
- Provider settings show the Base URL, key source and connection problems
  together. Changing an address or replacing a shared key protects other
  providers' keys and gives you a chance to check where the key will go.
  Connection errors distinguish an unknown address, an unreachable server,
  an untrusted certificate and a plugin refusal.
- Settings offers searchable choices for tools, models, voices and other
  installed options. Saves preserve unrelated changes made elsewhere and
  text entered while a save is underway. Bundle renames carry their allow
  and deny rules with them, or explain what prevents the rename.
- Agent tools for security lists and provider wrappers require the original
  lists when saving changes. Their instructions explain how to preserve
  concurrent edits, retain approval options and resolve conflicts.

### Schedules and linked chats

- Choose linked Telegram chats, web addresses or neither as a schedule's
  destinations. Run history shows what arrived, what failed and what may
  already have arrived. **Send again** retries outstanding deliveries
  without repeating the work. **Send here only** targets one destination.
- The schedule tool explains how to find linked chats, inspect delivery
  results and retry a particular destination using its recorded position. It
  warns that an uncertain delivery may arrive twice. The agent-definition
  tool explains which schedules stop when an agent is deleted and where to
  restore it.
- Schedule history distinguishes stopped scripts, failed checks and skipped
  follow-ups. Replies retain their formatting. Linked chats receive the
  answer to their own message, including an explanation when no answer was
  available or a reply was cut short. Telegram connection and token failures
  appear in channel settings.

### Workflows and plugins

- Answer pending decisions on a workflow run's page, with an optional note.
  Assembly reviews let you request repairs, accept findings with reasons or
  flag a contract question. Run cards show their current state, and
  interrupted runs can be resumed where available.
- Stopping a reply identifies workflow runs still going and offers to cancel
  them. Newly started runs report their ending back to the conversation.
  **Activity** groups workers beneath their runs and distinguishes
  simultaneous runs of the same workflow.
- Workflow status gives five recent worker summaries and five pending events
  at a time. The tool and authoring skill explain how to inspect an
  individual worker, find older questions, distinguish a hold from an event
  and wait for completion without polling.
- Workflow scripts can use `role`, `roleWork()`, `familiesDiffer()` and
  `answeredBy` to identify the models that answered. Shipped reviews base
  claims of independent model families on the answers received. The run
  record includes `served_family`.
- **Settings → Turn graph** lets you choose plugins for context assembly,
  conversation summarisation and memory tidying. Plugins can also replace
  message copying and transcript downloads, report progress during a tool
  call and offer settings drawn from installed tools, models, voices and
  other available choices.

### Surfaces and the browser

- Edit a library entry's name, description and tags without saving a second
  copy. Tags can contain commas. The library tool explains that topic
  matches come first, that an untagged entry may still fit and that saving
  again creates another entry. Where available, it points to
  `update_library_entry` for changes.
- Surface drafts stay with their surface across navigation and incoming
  replies. Failed saves leave your work available. A library reload
  remembers the session you opened it from, and failed refreshes distinguish
  unavailable information from an empty library.
- The browser supports website message boxes, including questions about
  leaving a page. Its tool instructions explain that a box pauses the page,
  replaces the snapshot and must be answered through `browser_act`.
- Sign-in input stays with the intended field and window. Click each
  ordinary field before typing when a site moves focus automatically.
  Recognised multi-box codes can still be entered together. Interrupted
  input returns the unsent portion, and newly opened windows undergo the
  same site permission checks as links.
- Stored secrets are masked more consistently in live replies, records,
  rewritten tool calls and transcripts, including shell-quoted and encoded
  values. The warning shown when sandboxing is unavailable identifies the
  local sockets that remain accessible.

### Older servers and cryptography exceptions

- Swage can now connect to servers offering only TLS 1.0 or 1.1, RSA or
  finite-field Diffie–Hellman key exchange, CBC or AES-CCM cipher suites, or
  SHA-1 signatures. Stronger options remain preferred, with post-quantum
  cryptography first.
- For a server older than current operating systems normally accept, use
  **Settings → Tools → Old servers**, or `[connections] old_servers` in
  `config.toml` for `swage run` and device connections. The exception
  applies to that host and port. Someone on the network could read or alter
  the traffic. Remove the entry to withdraw permission.
- SSL 3.0 and earlier, single DES, export-grade, unencrypted and anonymous
  cipher suites remain unavailable even with an exception.
- The desktop app's connection to its gateway uses its built-in browser
  engine's TLS. Programs Swage runs, including Git, the agent's browser,
  Codex and plugin processes, use their own TLS. These connections remain
  outside Swage's post-quantum preference.

## 0.3.0

### Before upgrading

- **Update API clients that delete conversations or topics.**
  `DELETE /api/conversations/{id}` and `DELETE /api/topics/{id}` now
  answer 200 with a body saying what the deletion did. They used to answer
  204 with no body. If your client tests for exactly 204, have it accept
  200.

- **Check schedules that an agent made or changed.** Each run is now held
  to the permissions of the conversation the agent was working in, where
  those allow less than the schedule's own session. A schedule made from a
  read-only conversation can therefore lose access it had. If one needs
  more, switch the permissions of that conversation, or make the schedule
  again yourself. Schedules no agent had a hand in run as before.

### Added

- **Run a script before a schedule calls a model.** The script can say
  there is nothing to do, so no agent is woken; hand what it found to the
  agent; or be the whole job and have its output sent as it stands. Set
  one on the **Schedules** page under **Run a script first**, or ask an
  agent to write one.
  - The page shows when the script last ran, what it wrote and why it
    failed. **Stop the script** ends a running one and keeps its schedule,
    as does `POST /api/schedules/{id}/script/stop`.
  - A script runs with its agent's permissions. If that agent has to ask
    before running commands, the run fails and says so.
  - A script that contains a stored secret's value is refused when you
    save it.

- **Sign in to a website yourself, in the browser your agents use.** The
  site then stays signed in for them. This helps where a site wants a code
  sent to your phone or a check that you are a person. It works from a
  phone, by keyboard alone, and when the gateway's machine has no screen.
  - Start from an agent's question, a session's actions, or Settings →
    Security.
  - Swage does not record your typing. It masks what you type in password
    fields and in fields the site marks for a code. The agent reads the
    rest of the page as it stands when you hand it back, so finish the
    step first: a password or code the page still shows may be read.
  - Handing a page back lets that session's agent open that website
    without asking you.
  - A passkey kept on your own device cannot be used there.

- **Drafts are kept.** What you type in the message box, pictures
  included, stays until you send or clear it. Each session has its own
  draft, which survives a look at another session, a reload, and a restart
  of the browser or the gateway. Drafts are kept only in the browser you
  typed them in, and pairing that browser again removes them.

- **See what tools add to a request.** The turn context inspector shows
  the size of each tool's definition. It also says whether the turn kept
  the conversation's earlier opening, or why it did not.

### Changed

- **Conversations make better use of a provider's prompt cache.** A
  conversation goes on opening with the instructions and tools its first
  turn was sent, where an edited guidance file or a new skill used to
  rewrite the opening and have the whole conversation charged for again.
  - The model is told of a change in a note after your next message.
  - What you take away, such as a folder's trust or a reference, is left
    out of the next request. What was already said in the conversation
    stays in it.
  - If you store a value as a secret, take it out of any guidance file
    too, because the model still reads it there.
  - To have the opening built again every turn, set `context.opening` to
    `built-each-turn` under `[experimentation.locations]`.

- **What an agent starts keeps to your permissions.** Helpers and their
  own helpers, conversations an agent opens and messages it sends to other
  conversations are held to the permissions of the conversation it is
  working in. If you switch a helper's own conversation yourself, your
  choice stands.

- **A conversation with branches opens on the thread last active**, not
  always on the main thread. A branch you abandoned is never chosen. An
  address with `?branch=main` opens the main thread, so change any saved
  link that relied on the old behaviour. Messages sent through the API, a
  channel or a schedule without naming a thread still go to the main
  thread.

- **Deleting a session also deletes the folder Swage made for its agent's
  files**, and deleting a topic does so for each of its sessions. Folders
  you attached are never touched. If something else uses a session's
  folder, it is kept and the page says where it is and why. The question
  before a deletion now says which work will be stopped and which
  schedules will go.

- **Project Docs is switched off in a fresh install.** Switch it on under
  Settings → Skills. An existing install keeps it as it was.

- Failures shown in conversations, in schedule histories and by the API no
  longer begin with "runtime error:". Update any script that looks for
  those words.

- **Text given to models has changed:**
  - The opening tells the model that Swage may add notes about changes
    later. Each note says that Swage wrote it, what it replaces, and that
    the rest still holds.
  - Skill instructions tell the model how to recognise a skill that is
    already loaded, and that one load is enough unless a summary replaced
    it or the skill was edited. Loading it again returns a short notice in
    place of the full instructions.
  - Tool descriptions leave out most sentences about tools the session
    does not have.
  - The `schedule` tool explains when a script can stand in for a model,
    what each way of ending means and what stopping a script does. An
    agent woken after a script is told that the task alone says what to do
    and that the script's output is information.
  - The new `browser_hand_over` tool tells the model to use it only for
    steps a person must take, and to bring the page to that step first.

### Fixed

**Messages and conversations**

- A message lost with a dropped connection is shown as **not sent**, with
  **Send again** and **Clear**. One still waiting for a connection says
  **not sent yet**, where the page used to say "Preparing reply…".

- Reloading the page no longer loses a message that was waiting to be
  sent. One that had not gone returns to the message box with the reason.

- A message refused after you moved to another session is given back, with
  a notice that opens the session it belongs to.

- A message sent while a session was connecting no longer disappears when
  you look at another session.

- If a branch is abandoned while you are writing on it, your text and
  pictures are kept.

- Messages held after **Stop** say that they have not been sent and that
  your next message sends them too.

- **Stop** works while another conversation is still being created.

- A reply that ends while its conversation is opening in a second tab no
  longer shows there as running.

- The list of threads no longer misses a branch made or abandoned
  elsewhere while another conversation failed to open.

- A page open on a session that is deleted elsewhere says that it was
  deleted.

- A stopped reply is no longer drawn as an error, and a delegated agent
  you stopped is described as stopped, not failed.

**Agents, tools and plugins**

- On Linux, browsers, plugins, Python programs, Codex and sandboxed
  commands are no longer ended by chance after ten seconds or more.

- When the agent's browser stops by itself, the agent is told at once and
  can open a page again. Its calls used to time out one after another.

- Websites stay signed in when the browser or the gateway restarts,
  including those whose sign-in lasted only until the browser closed.

- A file change that Swage refused is shown as not run, where it used to
  say that it might have.

- A plugin tool that fails because Swage refused a host says so, where the
  call or its failure names the host.

- A plugin's running process is held to changed limits without waiting for
  its next call.

**Schedules and security**

- A schedule's run that fails as it begins no longer leaves its
  conversation busy. The conversation shows what was asked and why it
  failed, and waiting messages are answered.

- Deleting a conversation or topic during a schedule's run is recorded in
  the schedule's history. A run whose session is gone no longer links to a
  different session.

- Settings → Security counts an allowed local socket, and an environment
  variable passed to commands, as relaxed checks. The installation's page
  also names each topic that has relaxed a check of its own.

- The turn context inspector masks a stored secret in more of what it
  shows, including folder paths and tool names.

### Cryptography exceptions

These are unchanged in this release:

- The desktop app's connection to its gateway uses its built-in browser
  engine's TLS, not Swage's settings that prefer post-quantum
  cryptography.

- Programs that Swage runs, such as git, the agents' browser, Codex and
  plugin processes, use their own TLS.

- Swage's own connections still refuse a server that offers only
  finite-field Diffie-Hellman or RSA key exchange, only CBC cipher suites,
  or only TLS 1.0 or 1.1.

## 0.2.0

### Before upgrading

- **Check plugins that an agent gave a stored secret.** The upgrade takes
  back every grant an agent made of a secret that is yours. A secret an
  agent stored counts as yours if you have rotated it, if it came from a
  recovery import, or if the conversation it was stored in has been
  deleted. Grants you made stay. If a plugin still needs a secret, grant
  it again on the Plugins page. Activity records each one taken back as
  `secret_revoked`, with the source `upgrade`.

- **Accept the new place of a folder you moved and left a link to.** An
  attached folder whose path is now a link gives agents no access until
  you do. Open the topic's settings, choose **Folders** and click **Use
  this path**. Accept folders attached inside a moved one in the same way.

- **Shipped workflows no longer choose models by name.** If you gave a
  model an alias such as `openai:gpt-6.1-sol` or
  `anthropic:claude-opus-5-5` so that a shipped workflow would start, that
  alias no longer has any effect on them. They run on the model of the
  conversation that starts them, or on the topic's default model where
  none does. To choose others, name them in the run's arguments, usually
  under `models`. `teardown-audit` no longer reads `auditFamily`, and
  `judgement-wave` uses `driverFamily` only to report whether its judges
  were of another family. Workflows you wrote keep the `defaultModel` they
  name.

- **Give every `gate()` in your own workflows its `criteria`.** A gate
  without them is now refused. It used to ask a model to judge the events
  against nothing.

- **Update skills or prompts that read `default` from `model_list`.** The
  tool now returns `conversation_model`, the model the conversation is on,
  in its place.

- **Update scripts that use these API routes:**
  - To read a saved provider's models, call
    `POST /api/settings/providers/{id}/models/refresh` in place of
    `GET /api/settings/providers/{id}/models`.
  - To export for recovery, call `POST /api/recovery/exports`, then
    `GET /api/recovery/exports/{id}` with the id it answers, in place of
    `GET /api/recovery/export`.
  - Treat 502 `provider_error` as a provider's failed model listing. It
    used to be 422 `validation_error`.
  - Send a valid `value` to `POST /api/secrets/{id}/rotate` for a managed
    secret, and none for a secret read from an environment variable or a
    file.
  - Don't create a secret with the `owner_kind` `agent`; it is refused. A
    secret you had given that owner now belongs to `operator`, and an
    agent can no longer grant it to a plugin.
  - Stop asking `POST /api/onboarding/channels/link-codes` for `dev_dm` or
    `dev_thread` codes. Only `telegram` is accepted; nothing ever took the
    others.

- **If you wrote your own client:** in a workflow run's detail, a model
  role can now be `null`, where it names no model. On the conversation
  socket, take a single `already_connected` as no proof that another view
  is open, and dial again before saying so. A new
  `session_materials_changed` event says that a conversation's reference
  material changed.

### Removed

- `SWAGE_MANAGED_GATEWAY` is no longer read. Swage can restart from its
  own page without it.

- Settings → Channels no longer offers link codes for anything but
  Telegram.

### Added

- **See every model call a session caused.** **Activity → Record → Model
  calls** lists a session's own calls and those of its delegated agents,
  workflow runs and memory passes. Each shows what it was for, its model,
  tokens, prompt-cache use, cost, how it ended and what was sent. **Model
  calls** in a session's actions menu opens the list for that session.
  Calls made inside Codex, Antigravity or Claude Code go out from those
  programs, so the list gives only what the program reported. Calls
  recorded before this release may lack their purpose or the request they
  sent. Swage now keeps the request of every streamed call with its
  record, so its store grows faster.

- **Cache prices.** A model's prices under `[pricing.models.<model id>]`
  can include `cache_read_price_per_mtok`, `cache_write_price_per_mtok`
  and `cache_write_long_price_per_mtok`, in microcents for a million
  tokens. A price you leave out changes nothing.

- **Passwords for one website.** Settings → Security → **Website
  passwords** stores a password that the browser types on that site and
  nowhere else. Give an agent the reference shown beside it to have the
  agent sign in.

- **Local sockets and hosts in Settings.** Settings → Security lists the
  sockets sandboxed commands may connect to, for the whole installation or
  a topic. **Hosts reached without asking** appears there where the
  sandbox's network is `proxy`. An agent granted `security_settings` can
  change both. If a listed folder is one the sandbox hides, commands see
  only its sockets.

- **Provider wrappers in Settings.** Settings → Providers changes the
  plugins that stand around every provider call. The change takes effect
  after a restart, which the page offers. An agent granted `settings` can
  do this too, and in a Workspace session you are asked first. An agent
  working on a handed-on task, or in a turn nobody attends, is not held
  for your answer.

- **Restart from the page.** Swage can restart itself however it was
  started. If its checks find that it could not start again, it says why
  and keeps running. They can't tell whether another program has taken its
  port.

- **Shell command time limit**, under Settings → Tools, for commands where
  the agent asks for no limit of its own.

- **Stored secrets that need attention.** Settings → Security names each
  secret Swage can't read, says why, and lets you enter its value again.

- **Workflow roles without a named model.** A role may leave out
  `defaultModel`, and may be marked `lightWork` to use the Light work
  model first. `workerFamily(role)` tells a script which vendor's model a
  role runs on.

- Settings → Channels says which topic each unused link code leads to.
  Settings → Skills lists skills that only one agent has, so you can
  switch them off.

### Changed

- The Effort menu says what **Model's default** comes to, as in "Model's
  default (High)", or that it isn't known.

- A number typed in Settings → Tools or Settings → Generation is saved
  when you leave the field or press Enter, not while you are typing.

- In a session that reviews actions, an agent that changes which agent new
  conversations start as now asks you first through `agent_definition` as
  well as `topic`. Answers you had Swage remember for `agent_definition`
  are asked again once, and now cover a single action.

- A stored secret shorter than four characters is no longer hidden in
  records, because hiding it made the text unreadable. Settings → Security
  names any such secret.

- An agent granted `channel` sees that a link code is unused and where it
  leads, but not the code itself. It still gets a code it issues.

- After Swage restarts, a conversation on a Codex model continues in a new
  Codex thread. The thread is given the conversation's messages, but not
  the output of commands Codex ran earlier.

- An agent can no longer clear your choice of Python interpreter, browser
  program or extra browser hosts.

### Changed in what agents are told

This wording has not been tried against a model.

- **Missing folders.** An agent whose attached folder is gone is told that
  it has probably moved and is not to be taken for empty. It is told not
  to start the project again unless you ask for that knowing the folder is
  missing, and to say that it is missing. If the folder's path now leads
  elsewhere, the agent is told not to work there on its own account and to
  tell you. With the `topic` tool, it is told how to point the topic at
  the right place.

- **Sandbox refusals.** When the sandbox keeps a command from a socket, a
  host or Swage's own port, the result says so. For a socket, it says what
  you can change.

- **Which model work runs on.** `model_list`, the workflow-authoring skill
  and the shipped build skills say that work naming no model runs on the
  conversation's model. They also say how to name a model from another
  family for an independent check.

- **Tool descriptions.** Those for settings, security settings, secrets,
  plugins, channels, topics, schedules, remembered answers, recovery
  exports, model providers, agent definitions and session effort have been
  corrected to match what the tools do.

### Fixed

**Security**

- The browser an agent drives can no longer open Swage itself. Listing
  `localhost` as an allowed host used to let an agent reach Swage's pages
  and answer its own approvals. Other ports on that host still open. A
  page also can't preload Swage, or a site you haven't allowed, ahead of a
  click.

- One stored secret that can't be read no longer stops the others from
  being hidden. If you have had such a secret, consider changing the
  others: anything already recorded is not rewritten.

- Secrets restored from a recovery bundle are hidden from records at once.

- An agent that stores, generates or rotates a secret is no longer sent
  its value.

- Giving an agent's secret a value of your own takes back that agent's
  grants of it to plugins.

- An attached folder replaced by a link no longer gives agents wherever
  the link leads.

- An agent handed work inside a read-only folder can no longer change its
  files with commands.

- A page on another site can no longer make Swage save a model listing or
  capture a recovery export.

**Conversations**

- A message sent while a conversation is connecting waits and is sent
  once. If it can't be sent, it returns to the message box with the
  reason. **Stop** also takes back a message that has not been sent yet.

- "Open in another tab" appears only when another tab has answered.

- An answer given the moment a question appears is no longer refused.

- Topics, folders, default surfaces, reference material and branches
  changed by an agent or another browser show in open pages without a
  reload.

- Choosing a conversation's model through the API accepts an alias, and
  the model and its effort are saved together.

**Folders and topics**

- A project folder you moved or renamed is reported gone. Swage used to
  make an empty one in its place.

- The first folder attached to a topic becomes its default, whoever
  attaches it.

- Deleting a conversation or topic first stops what is running in it. A
  topic that can't be deleted says why, and nothing in it is stopped.

**Codex and sandboxed commands**

- Codex works on computers that keep AWS or Kubernetes credentials, where
  every turn used to fail.

- Every command Codex starts is recorded, including those its sandbox
  stopped. A Codex turn's tokens and cost count every model call it made.

- Sandboxed commands can create local sockets and named pipes in their
  workspace, so `tmux`, test databases and `mkfifo` work.

- With the sandbox's network set to `proxy`, plugin processes can reach
  the network through the recording proxy while a turn that called them
  runs. They had no network at all.

**Workflows, schedules and delegated work**

- Every shipped workflow starts whatever your models are called, even with
  only one.

- A failed run's page shows the call it failed in and the events still
  waiting.

- An agent that lists or reads workflows sees the ones it would start.

- **Run now** answers as soon as the run begins, and the run continues if
  you close the page. An agent is told about the run it started.

- A scheduled run that fails as it begins no longer leaves its
  conversation busy.

- Work delegated to an agent whose own models are all off runs on the
  conversation's model.

**Settings, secrets and channels**

- An agent's change to Settings is refused if any part of it would do
  nothing. It used to be told that the change had saved.

- An agent can switch the compaction threshold between tokens and
  messages.

- A local provider or search service stays reachable when an agent changes
  only the path of its address.

- **Trust this address** beside web search trusts the saved address, not
  one you are still typing.

- Replacing a secret with an empty or unsuitable value is refused, and the
  working one stays.

- Quick changes to Appearance and Accessibility end on the last choice you
  made.

- A Telegram chat linked again moves to the topic and agent its new code
  names.

- Stopping an agent that is waiting to remove a plugin leaves the plugin
  installed.

**Records and the gateway**

- What an agent does in your place is recorded as that agent's.

- Related work is still known as related after a session between is
  deleted. Sessions opened by 0.1.0 or earlier don't have this.

- A change of the sandbox's network is recorded as what it was and what it
  became.

- `swage gateway pair` works on a gateway bound to one address, such as
  Docker's `172.17.0.1`.

### Connections Swage doesn't secure itself

- The desktop app's connection to its gateway uses Electron's own TLS, so
  it doesn't follow Swage's TLS rules.

- Programs Swage starts use their own TLS. These include git, Codex,
  Antigravity, Claude Code, the browser that browser tools drive, and any
  command or plugin process.

## 0.1.0

### Before upgrading

- **Sandboxed commands can't use local sockets unless you list them.** If
  your agents' commands use Docker, Podman, a database, the Nix daemon or
  another service through its Unix socket, name the socket, or its folder,
  under `[sandbox]` in `config.toml`, for example
  `local_sockets = ["/run/postgresql"]`. Naming Docker's socket lets a
  command do anything on the machine that Docker can. Your SSH agent needs
  no entry.

- **Sandboxed commands can't use the gateway's port number.** With
  `sandbox.network` at `open` (the default), commands are refused the port
  the gateway listens on (3000 by default), on every machine. If a command
  tests a development server on that port, move the server to another port
  or give the gateway a different one.

- **The browser types a stored secret only where its scope allows.** If an
  agent signs in to a website with a stored secret, check that the
  secret's `scope_kind` is `global`, or is `site` with that website's
  address as its `scope_id`. Otherwise create it again as a `password`
  with the `site` scope. Provider keys, channel tokens, device
  credentials, plugin secrets and sign-in tokens are never typed into a
  page. An answer that let the browser type without asking no longer
  covers secrets: where typing is reviewed, Swage asks about each secret
  on each site.

- **Delegated agents run on the conversation's model, not the Default.**
  They also use the effort chosen for the conversation. Workers of a
  workflow the conversation starts run on its model too, though not at its
  effort. If you relied on this work going to the Default, name a model in
  the agent's definition, its configuration or the task, or mark the work
  light and choose a Light work model. If the conversation's model has
  been switched off or removed, the work is refused by name instead of
  moving to another model.

- **Voice no longer follows the Default model's provider.** If more than
  one of your providers speaks OpenAI's protocol (OpenAI, OpenAI Responses
  or OpenRouter) and you use voice, choose the voice provider under
  Settings → Voice. Until you do, voice is unavailable and says why. With
  only one such provider, there is nothing to do.

- **An agent can no longer switch a conversation's permission preset.** If
  a prompt, schedule or skill has an agent do this with
  `security_settings`, switch it yourself from the conversation's
  **Permissions** menu, or set the preset that new sessions start under
  for the topic or the installation. `pending_question` can't approve
  another conversation's switch to unrestricted either.

- **A wildcard grant no longer includes `turn_graph`.** Grant it by name
  or through a bundle that lists it.

- **Add the new tools to a saved `configuration` bundle.** If you have
  ever saved Settings, your `config.toml` holds the `configuration` bundle
  as your release shipped it. To give agents with that bundle `settings`,
  `skill`, `channel` and `turn_graph`, add them under Settings → Tools →
  Tool bundles, or under `[tools.bundles]` in `config.toml`. If you saved
  Settings before 0.0.8, `session_effort` is missing from
  `session-authoring` in the same way.

- **If you wrote your own client for the conversation socket:** `token`
  and `reasoning` frames now arrive as the model writes them, with
  registered secrets unmasked, so don't log them as safe text. Start the
  reply again on `output_schema_retry`, and replace the live text with the
  recorded reply when it arrives. `swage run` output and
  `/api/turns/follow` stay masked.

### Use Codex, Antigravity or a Claude subscription

- **Codex is a provider again.** Swage runs the Codex program installed on
  its computer, on a ChatGPT sign-in made in Settings → Providers. Codex
  runs commands and changes files only as the session's `shell`,
  `file_edit` and `file_write` grants allow, and only where the session's
  own commands may. A command that wants to leave Codex's sandbox raises
  an approval card, as does anything `require_approval` covers; a command
  you allow may run outside that sandbox. Unrestricted sessions, and those
  that skip questions, raise no cards. In a scheduled turn, with nobody to
  ask, commands stay inside Codex's sandbox unless the session is
  unrestricted, skips its questions or has its sandbox turned off.

- **Run turns on a Google or Claude subscription.** Add an Antigravity or
  Claude subscription provider in Settings → Providers, and sign in
  through the program itself (`agy login` or `claude auth login`). Swage
  never reads or keeps the sign-in. It refuses the turn if the program
  would use an API key or a cloud provider instead. It can't tell whether
  a Google sign-in is billed by use through a Google Cloud project.
  - Claude Code works through the session's tools alone.
  - Antigravity also has tools of its own. What it does with them is
    checked against the session's permissions.

- Models on these three kinds of provider serve conversations only.
  Delegated agents, and work that asks for a single completion, are
  refused on them. Antigravity and Claude Code turns take text only.

### Agents can change more of what you can change

- **Settings.** An agent granted `settings` can change providers and
  models, the Default and Light work models, generation presets, voice,
  tool settings, and Appearance and Accessibility.
  - It can't attach a key the installation already holds, change where a
    provider with a key sends it, sign a provider in or out, choose the
    programs the gateway runs, or widen the hosts the browser may reach.
  - It can point a provider or web search only at a public address, or at
    one you already use. Settings marks such an address until you choose
    **Trust this address**, and no plugin is handed a secret you granted
    it for calls there.
  - A Settings page you have open shows an agent's change as it happens
    and keeps what you are typing.

- **Secrets.** The new `secret` tool lists stored secrets without their
  values, and stores, generates, rotates, revokes, restores and checks
  them. A generated value is shown to no one.

- **Skills.** An agent granted `skill` can switch a skill on or off for
  every topic.

- **Channels.** An agent granted `channel` can read Settings → Channels
  and issue a code that links a messaging account.

- **Plugins.** `plugin_package` can remove a plugin, and grant it a secret
  or take the grant away. An agent can grant only a secret an agent
  stored, and only until you give that secret a value of your own.

- **Topics and conversations.** An agent granted `topic` can choose the
  agent new conversations start as, and list folders on the gateway's
  machine to find one to attach. An agent granted `conversation` can read
  and set another conversation's effort.

- **Remembered answers and recovery.** The new `remembered_answer` tool
  lists and forgets remembered answers. The new `recovery_export` tool
  captures and lists recovery exports but never reads one; you download it
  from Settings → Recovery.

- **Waiting workflow runs.** An agent granted `workflow_question` can
  answer a run waiting in any topic, but not one its own work started. No
  agent can answer a run that a conversation started on 0.0.8 or earlier.
  `POST /api/workflow-runs/{id}/holds` answers a decision hold from any
  client.

- A `*` grant never includes `settings`, `secret`, `channel`,
  `turn_graph`, `workflow_question`, `security_settings`,
  `conversation_turn` or `pending_question`. Grant each by name, or
  through a bundle that lists it. If the agent's definition sets tool
  permissions, both that definition and Settings → Tools must grant it.

### Added

- **A Light work model** beside the Default, in Settings → Providers or as
  `light` under `[models]`. An agent definition or a delegated task can be
  marked light to run on it, unless a model is named. Workflow wake checks
  that name no model use it too. With none chosen, light work runs on the
  conversation's model, or on the Default where it belongs to no
  conversation.

- **Skill switches.** Settings → Skills switches each skill on or off for
  every topic. A skill that is off is offered to no agent, has no slash
  command, and its workflows don't start.

- **Prompt caching on more providers.** Swage now asks Anthropic,
  OpenRouter and OpenAI to cache the repeated part of a conversation. For
  Claude models it asks for an hour. Cache use is recorded for each call,
  and `GET /api/operator/prompt-cache` reports it by provider and model.

- **Secrets for one website.** Create a secret through the API with
  `scope_kind` `site` and the site's address as `scope_id`, and the
  browser types it nowhere else.

- **A voice provider setting**, under Settings → Voice.

- **New guides** cover running Swage in a container, prompt caching and
  installing a build.

### Changed

- **Replies and reasoning appear as the model writes them.** Text is no
  longer held back to mask a secret, or until the turn ends where a hook
  or output schema applies. An open conversation can therefore briefly
  show a registered secret that the model repeats. The saved reply is
  masked and replaces it when the turn ends.

- **Appearance and Accessibility choices are held by the gateway**, so
  every browser you use follows them. A browser keeps its own choice
  wherever the gateway holds none.

- **Browsing for a folder** opens at the nearest folder that still exists
  and says so. Hidden folders stay out of the list until you ask for them.
  The keyboard keeps its place in the list, and each browse button names
  its folder for screen readers.

- **Four development skills ship switched off on new installs:**
  `assembly`, `commission`, `maestro` and `shakedown`. Upgraded installs
  keep them on.

- An agent with `pending_question` can't answer a question from a
  conversation it opened itself. Neither `pending_question` nor
  `conversation_turn` works in a session whose parent conversation was
  deleted.

### Changed in what agents are told

This wording has not been tried against a model.

- An agent whose definition names tools it isn't given is now told which
  ones, why, and where that is changed. The text asks it to say so in its
  reply when the work needs one. Settings → Agents shows you the same.

- Agents are told that a tool mentioned in another tool's description is
  theirs only if it is itself offered.

- The `delegate` description says a delegated agent runs on the
  conversation's model unless its task or its agent names one, and
  describes the light-work mark.

- The `shell` and `python_execute` descriptions say what a stopped program
  returns, and how output that is incomplete or isn't UTF-8 is marked.

### Fixed

**Security**

- A sandboxed command can no longer act as you. With the network open, it
  could call the gateway's own API to read stored secrets, answer
  approvals or change settings, and could start programs outside the
  sandbox through your session bus or Docker. Full protection needs Linux
  7.1 or later. On an older kernel, `swage gateway status` and the web UI
  name what can't be refused.

- An agent with the browser can no longer have a model provider's key, or
  a secret kept for something else, typed into any page it has open.

- The browser an agent drives no longer opens a debugging port that other
  programs on the machine could use to control it.

- `url_fetch` and the browser refuse this machine's own addresses,
  including a global IPv6 address.

- A form submitted into a frame already loaded from another site is held
  to the browser's allowed sites. A frame inside such a frame is still not
  checked.

- Asking for approval of a tool now covers that tool when a bundle has the
  same name. With a bundle called `shell`, `shell` itself ran without
  asking.

- A turn graph change that can't be recorded is refused.

**Turns and tools**

- Stop and time limits keep the output that shell and Python programs had
  already written, and say when some could not be collected. They also end
  every process a Python program started.

- Output that isn't UTF-8 is saved exactly and marked. Long Python output
  no longer fills the gateway's memory.

- Calls stopped part-way are shown as stopped, not failed.

- Stop reaches a delegated agent from the moment it starts. An agent
  working on its own is reported as soon as it ends, without waiting for
  `turn_end` hooks.

- An agent delegated to on a Codex model is refused even where a provider
  with an API key has a model of the same ID. It used to run there, and
  could be billed to you.

- A workflow worker held open with a `task` can take more than one turn.

- Later turns send earlier tool rounds as they were first sent, so the
  provider's prompt cache can serve more of the conversation.

- A click that opens a page succeeds even if the page holds a frame on a
  site the browser may not open.

- Reasoning keeps its place between tool calls when you reopen a
  conversation.

**Gateway**

- Starting a gateway over many old conversations no longer runs a memory
  pass over all of them at once. At most three passes begin at a time, all
  on the curator's configured model. Failed passes wait longer before each
  retry, and archived conversations are left alone until a new turn brings
  them back.

- Swage builds from source again. The 0.0.8 tag still doesn't build, so
  build from this release or a later one.

### Connections Swage doesn't secure itself

- The desktop app's connection to its gateway uses Electron's own TLS, so
  it doesn't follow Swage's TLS rules.

- Programs Swage starts use their own TLS. These include git, Codex,
  Antigravity, Claude Code, the browser that browser tools drive, and any
  command or plugin process.

## 0.0.8

### Before upgrading

- **llama-swap metadata is no longer read.** Swage ignores a llama-swap
  listing's `meta.llamaswap` block. A saved listing keeps its answers
  until the next successful listing read. Before upgrading, check which
  models get any of the following from that block: their display name,
  chat availability, token limits, tool use or image input (`name`,
  `type`, `context`, `output`, `tools`, `input`), or their reasoning
  support, levels, default, request fields and replay (`reasoning`,
  `reasoning_levels`, `reasoning_default`, `reasoning_key`,
  `reasoning_toggle`, `reasoning_replay`). An embedding model identified
  only by `type` may appear in chat, and a model whose output limit came
  only from `output` loses that limit. Set what is missing in the model's
  row in Settings, or use a provider wrapper that writes the answers under
  `swage` on each listing entry.

- **Calls under a provider wrapper ignore the proxy settings.** A call
  under a placed wrapper now goes straight to its provider on a connection
  the gateway opens for that call alone, not through `HTTPS_PROXY` or the
  other proxy variables. If your machine reaches its providers only
  through such a proxy, calls under a placed wrapper will fail to connect.
  If an endpoint can't be reached or its certificate can't be verified,
  the call now fails before any wrapper is asked, so a wrapper that logs
  every call no longer sees those calls.

- **Device registration no longer follows redirects.** A device
  registering with its gateway no longer follows a redirect, matching
  `swage run`. If the gateway address answers with a redirect (for example
  a proxy sending `http://` on to `https://`), registration fails and
  names the status it got. Register the device with the address the
  redirect leads to.

- **`wss://` links need modern TLS on anything in front of the gateway.**
  Since 0.0.4, the command line's and devices' WebSocket links use rustls,
  and they connect only to servers offering TLS 1.2 or 1.3 with an ECDHE
  or post-quantum key exchange and an AEAD cipher suite. A reverse proxy
  that offers only DHE or RSA key exchange, only CBC suites, or only TLS
  1.0/1.1 is refused. The 0.0.6 notes wrongly said nothing that connected
  before would be refused. Check the TLS settings of anything in front of
  a gateway you reach over `wss://`.

- **Remembered skill answers for changed skills are dropped.** Upgrading
  drops an answer remembered for a skill whose files have changed since
  you answered, or whose directory is gone, and records the drop in the
  audit trail. Swage asks again the next time the skill is used. To keep
  such an answer, restore the skill's files as they were before you
  upgrade. Shipped skills are compared with the files this release ships,
  so a shipped skill that this release changes is asked about again. Skill
  answers are now kept against a SHA-384 digest of the skill's files (it
  was SHA-256). If a skill's files can't be read, the gateway does not
  start and keeps every answer; start it again once the files can be read.

- **Direct upgrades from 0.0.2 or 0.0.3:** keep the configuration and
  saved model listings beside the store. A queued request's unique model
  alias is converted to the key it names. A request that matches neither
  an available key nor a unique alias is refused when the queue drains;
  choose an offered model and send it again.

### Changed for agents

- The `topic` tool now names its operations (`list_topics`, `update_topic`
  and so on) instead of `list` and `update`. As a result, any answer
  remembered for a topic change is asked again the first time. Its listing
  no longer includes each topic's security checks; agents read those with
  `security_settings`.

### Agents can change what you can change

- An agent you grant `topic` can create and delete topics; attach, detach,
  trust and relink a topic's folders; choose the surfaces a topic's new
  sessions open with; and rename, describe and tag a topic.

- An agent you grant `conversation` can start, branch, stop and delete
  conversations, remove attached material, switch a conversation to
  another model and attach reference material.

- An agent you grant `workflow` can read a saved workflow's script, and
  stop or resume a workflow run.

- An agent you grant `surface` can read and change any conversation's
  surfaces and the surface library, including editing and deleting notes.
  Notes it writes are recorded as its own.

- The `schedule` tool can start a run now and list a schedule's runs.

- An agent you grant `turn_graph` can read the turn graph, compare
  revisions, propose a revision and put an earlier one back into service.

- An agent you grant `conversation_turn` by name can send, edit and
  resend, ask again, retry, or run a plugin's reply control in another
  conversation on your behalf.

- An agent you grant `pending_question` by name can answer a question
  another conversation is waiting on you for, and have the answer
  remembered. A remembered answer an agent gave never answers that agent's
  own work; Settings shows this beside the answer.

- An agent granted the new `session_effort` tool (part of the
  `session-authoring` bundle) can read and change its own session's
  effort, and tells you first when the change costs the prompt cache.
  `model_provider` reads and sets whether a change of effort costs a
  model's prompt cache.

- Each of these does what the matching screen does and is recorded against
  the session that made it. An agent can't stop or delete its own
  conversation, or delete the topic it is in. In a session that reviews
  actions, Swage asks you before an agent attaches or trusts a folder,
  sends a message, or answers a question.

### Added

- **Change a session's effort mid-conversation** from the composer's
  Effort menu. The change applies from the next reply and shows wherever
  the session is open. Where the change would lose the provider's prompt
  cache (as it does for Claude models wherever they are served), the
  composer asks first. Settings says, for each model, whether a change
  costs the cache. The menu offers only what the chosen model takes:
  Off/On for a model whose reasoning only switches, the model's own levels
  where it has them, and no menu where the model takes no effort setting.

- **The assistant edits your memory when you ask.** Ask it to remember,
  correct or forget something; it changes your memory and says which page
  it changed and how, citing your message. This works only in
  conversations you opened, not for delegated agents, workflow workers or
  scheduled runs. The curator still reads each conversation once it falls
  quiet.

- **Provider wrappers see the connection before a request leaves.** A
  wrapper is told the peer address and, over TLS, the session's version,
  group and cipher suite, the peer's certificates, the SHA-384 digest of
  its public key, and the RFC 9266 channel binding. A wrapper package can
  declare paths where a provider publishes evidence about itself. The
  gateway reads each one over the same connection, records the read and
  passes the answer to the wrapper, so a wrapper can refuse a provider
  whose attestation is missing, stale or bound to another connection.
  Settings → Providers lists the paths each placed wrapper has read.

- A wrapper's request handler receives `purpose` (`listing`,
  `count_tokens`, `round` or `speech`).

- A model listing entry can describe a model in Swage's own terms under
  `swage`: reasoning request fields, how far earlier reasoning is sent
  back, and whether an effort change loses the prompt cache. Settings
  shows the listing's answer.

- `just data-root-algorithms <data root>` names the algorithm of each hash
  and key Swage keeps in a data root, and fails on any hash other than
  SHA-384 or SHA-512. Your own keys and certificates under `secrets` are
  named but never fail the check, and anything it can't read is listed as
  unread.

- A turn's context view shows how long preparing a long conversation took,
  for the whole pass and for each model call in it.

### Fixed

- A turn now ends, saying what was refused, once the same call with the
  same arguments has been refused without running as many times as
  `max_identical_failures` under `[tools]` allows (three by default).
  Before, such a turn kept going until stopped.

- Models on OpenAI Responses providers can call tools with only the
  arguments they need. Tools with optional or mutually exclusive
  arguments, such as the file reader and the surface writer, used to
  refuse the call.

- Every connection Swage opens now starts with the post-quantum
  key-exchange offer, even to a server that agreed a classical exchange
  last time. This covers `swage run`'s link to a gateway and the webhook
  and Telegram clients.

- A webhook delivery on a machine whose certificate store can't be read
  now fails with the reason, instead of breaking every later delivery.

- Messages reach the model exactly as typed, including skill commands,
  indentation and surrounding whitespace. A skill name inside code
  (inline, fenced or indented blocks, quotes, lists, table cells) stays
  text. A skill named in a queued message loads in that message's own
  turn. **Try again** recognises any failed request, including a batch of
  queued messages. Choosing a skill from the list keeps the word already
  typed after the slash.

- `file_list` and `file_search`: `./*.rs` matches only the requested
  directory, `./**` reaches nested folders, results already found are kept
  (marked as a partial page) when a subtree is unreadable or a deadline
  hits, and searches run faster.

- Shell and Python calls keep output collected before Stop or a time
  limit. Python exceptions show what the program printed. Reading an empty
  file from line one returns empty text.

- The memory curator no longer overwrites a change made to a page while it
  was working on that page.

- Diagnosing a session that keeps hitting walls reads its history once,
  shares it among readers by size, and is no longer cut off at 1,024
  tokens.

- The composer follows a model switched from another window or by an
  agent. Reasoning and tool folds stay open when a reply finishes. Folded
  tool groups say which calls didn't run. Live replies and surface cards
  stay on their own thread and branch. Surface cards show current titles.
  A failed surface creation keeps your input. The narrow-window layout is
  fixed.

- Schedules: editing keeps unchanged fields and the original timetable.
  The page shows changes from other clients and follows runs past a
  skipped one. Schedules no longer run as the memory curator.

- Activity separates waiting workflows from running work, and a stopped
  turn no longer reads as running.

- Settings keeps locally refused edits across navigation and warns before
  a reload discards them. The save notice no longer covers controls.
  Models kept on for diagnosis are named and stay on when you switch a
  group of models off. Settings → Plugins shows whether turn functions are
  on. A model list read gives up after 30 seconds in total, not 30 seconds
  per page.

- `swage device connect` explains each failed attempt on standard error
  and stops at once when interrupted. `swage run` names the input or
  output that failed, and retries a temporary error after a disconnect
  without resubmitting the prompt.

- `gateway stop` and `gateway restart` explain why the data root couldn't
  be opened. Restart checks provider placement and the next start's
  directory first, and ignores unrelated systemd environment values.
  Startup errors name the file involved.

- Sandboxed agents are told how SSH authentication works, and the gateway
  warns when the SSH agent has no identities. A read-only sandbox sees the
  gateway's provider placement.

- A plugin's reply control can read the conversation's active skill files.

- An ended turn always releases its conversation.

### Connections Swage doesn't secure itself

- The desktop app's own connection to its gateway uses Electron's Chromium
  TLS, which Electron gives no way to configure, so it does not follow
  Swage's TLS rules. Programs Swage starts (git, the Codex app server, the
  browser driven by browser tools, and any command an agent or plugin
  runs) use their own TLS.

## 0.0.7

### Before upgrading

- Check any files you placed directly under `general/` for topic settings.
  General sessions now load `general/config.toml`, instructions and skills
  from that directory before applying agent overrides.

### Added

- Type `/` in a message to choose from the commands and skills available
  to the selected agent in the topic. A skill name such as `/research`
  works anywhere in a message, in chat and in `swage run`: it loads the
  skill and sends the whole sentence. One message can name several.

- Agents can load a skill themselves when a task fits it, then read its
  reference files and run its scripts without asking for access to the
  folder. Open the folded line above a reply to see which skills the turn
  started with.

- When Swage asks about loading a skill or running one of its scripts in
  the sandbox, you can trust that version of the skill for the session,
  in the topic or everywhere. Its scripts then run without further
  questions until a file in the skill changes. Forget the answer in
  Settings.

- Agents can find files by name across a directory tree, restrict a text
  search to matching filenames, match case, ask for paths only and read a
  range of lines. Web search can request later pages.

- Open **Settings → Topics → General** or click **General** above a chat to
  attach folders, edit the name and description, choose a starting agent,
  set default surfaces and tags, view sessions or adjust security for the
  default topic.

- While Swage prepares a reply, the conversation shows the elapsed time
  and says when it is summarising the history. Readable reasoning streams
  into **Thinking…** as the provider sends it, apart from the answer, and
  stays among the folded tool results as a **Reasoning** entry after a
  reconnect or a reload, including on a turn that stopped or failed before
  it replied. A tool is named as soon as the model starts writing its
  call: open **Preparing** to follow the arguments as they arrive.

- A plugin can offer a model picker for the completions it asks for. A
  settings field with `selector = "completion_model"` lists the models
  switched on in Providers, and **Conversation model** follows the
  conversation. A saved model that is later switched off stays in the
  picker, marked unavailable, and the section's other settings can still
  be saved around it. `plugin_settings` lists the keys a field accepts.

- The **Active thread** menu numbers a conversation's branches in the
  order they were made and shows when each began.

### Changed

- File listing, file search and Python default to five minutes. Web search
  and URL fetch default to two minutes. Agents can choose a time limit for
  each call. Explicit Python time settings still apply.
- File and web tools support smaller pages within the topic’s output limit.
  Long directory listings and web searches include a continuation. Python
  saves long printouts for reading without repeating the program.

- Shell commands default to five minutes. An explicit `[tools]` setting
  of `shell_timeout_secs` still sets the default. Agents can now set
  `timeout_secs` for one command, from 1 to 3,600 seconds. Failed calls
  show how the command ended and retain output even on timeout.

### Fixed

- **Try again** sends a failed request once. The provider used to receive
  the failed copy and the new one in the same message. The transcript
  still keeps every attempt.
- Stop ends a turn that is still preparing its context. A turn stopped
  while Swage was reading or summarising a long history could stay
  pending and go on to ask the model for a summary.
- Stop withdraws a model request that a plugin step or hook has waiting
  through `swage.complete`, and records it as interrupted. A `turn_end`
  hook can still make its calls after the turn has stopped.
- After returning to Main in a new session, a late reply on a branch no
  longer appears on Main as well.
- Opening a plugin with per-model settings no longer warns about each
  model switched off in Providers. Their saved overrides are kept for
  when the model is offered again.
- On Btrfs, start refuses a data root still held by a running gateway
  that locks only the directory, as release 0.0.3 does. It could miss
  that lock when it could not read the running gateway's open files, and
  start beside it.

## 0.0.6

### Before upgrading

- Sandboxed SSH and Git over SSH use your SSH agent. Private keys under
  `~/.ssh` are hidden. Start the gateway with `SSH_AUTH_SOCK` pointing to
  your agent and check `ssh-add -l` lists the key you need. The sandbox
  cannot write `~/.ssh/known_hosts`, so connect to new hosts from your own
  shell first to verify and record their keys.
- To let an agent change security settings, including its running session’s permission preset, grant `security_settings` by name or through a named bundle. A wildcard alone excludes it. Replace grants for `session_permission_preset` with `security_settings` only where the agent should also be able to edit installation and topic security settings.

### Added

- New chats start with **Assistant**. Choose another starting agent in Settings → Agents or override it under a topic’s Agents tab. The chat picker still offers Assistant. If the chosen agent becomes unavailable, new chats use Assistant.
- Browse folders on the gateway when attaching or relinking a topic workspace or selecting a local plugin package.
- **Switch on** and **Switch off** above a provider's models in Settings
  switch its models together: all of them, or with a search typed, the ones
  the search found. A provider listing hundreds of models can be cut down
  to the few wanted without switching each row.
- **Settings → Accessibility**, kept in the browser: movement on, off or
  following the system's reduced-motion setting; the background pattern on
  or off; more contrast; underlined links; and text size and spacing. With
  movement off the page draws no animation frames.
- A reply's tool calls fold into one line that says what was done ("Ran 4
  shell commands, read 2 files") and opens to the calls themselves. A call
  that went wrong is named on the folded line and stands open inside the
  group, and a surface or workflow run a call produced is drawn as a card
  beside the group, never inside the fold.
- A schedule can be changed and deleted from the **Schedules** page, which
  also shows each schedule's runs. Until now a schedule could only be made,
  paused and run from the interface.
- `surface_write` and `surface_library` with `add` return `view_url`, the
  app address of each surface they changed or created, as `workflow_run`
  already does. `RecentSession` carries `opening_message`, the first message
  the person sent, which the session list names an untitled session by.

- The conversation view draws a running reply's passages and tool calls in
  the order they arrived, keeps that order when the reply settles or reloads
  where delivery order was recorded, replays a running turn from its start
  after a refresh or dropped connection, and replaces a silent socket after
  fifteen seconds. For conversation-socket clients: `attached` is the first
  frame of every admitted socket; answer every `heartbeat` frame or be
  released after ten seconds; name channels in the upgrade query (a later
  `subscribe` takes effect at its `subscribed` acknowledgement and replays
  nothing); and `MessageView` carries `parts` in place of `tool_calls`.
- A client can submit a turn and follow it on its own WebSocket at
  `/api/turns/follow`. The gateway sends the polling ID in `ready` before
  the client submits. The stream carries tokens and the settled outcome
  or an audit error. Any number of clients may follow their submissions
  in the same conversation while it is open in a browser. Followed
  submissions use the same unattended policy as `POST /api/turns`.
- `GET /api/turns/{turn_id}` names, for a turn that has ended, the models
  and providers that supplied its reply or part of it (`serving_models`,
  each with `model_id`, `provider` and the configured `provider_id` where
  it was recorded), read from the turn's own record, so a reply stays
  attributed after the conversation moves to another model. A failed or
  interrupted attempt counts where its output reached the turn, and a
  Codex turn names what its app server reported serving it.
- `swage run` follows its own submission while a browser can view the
  conversation. It activates a skill named at the start of the prompt,
  applies the unattended approval policy and reports incomplete replies.
- Stopping a turn during inbound admission returns the untouched inputs to
  the front of the queue. The open conversation shows them waiting again.

- A model takes its capabilities from what its provider's model listing
  declares: display name, context window, output limit, whether it reads
  images, whether it takes tools, its effort levels, default level and
  off switch with the request fields they go in, and how far its earlier
  reasoning is sent back. Swage reads llama-swap's `meta.llamaswap` model
  metadata, OpenRouter's listing fields and the plain OpenAI-compatible
  ones, and a plugin adapter's `models()` declares the same answers. Each
  value comes from the model's own setting, else the listing, else the
  protocol's default; Settings, the `model_provider` tool and
  `swage.model()` say which. What a listing declares is kept in
  `model-listings.json` beside `config.toml` and followed as it changes:
  from Settings, at gateway start and hourly, with each change recorded in
  the audit trail. Media cost tables are not read.
- Every model a provider's listing names is offered without anyone adding
  it, under the key `<provider>/<model>`, and leaves when the listing drops
  it unless something is set on it. Each model has an **Offered** switch in
  Settings: a model switched off (`offered = false`) is offered nowhere a
  model is chosen and keeps everything set on it. A model with a row in
  `config.toml` stays when the listing drops it, marked as missing from it.
  A Google provider reads the Gemini API's model listing. The Discover
  section's add step is gone; **Read listing** reads a listing again now.
- The composer names its effort and model menus beside them.
- A model says whether it takes tools (`supports_tools`, also from its
  listing); a turn on a model that takes none runs with no tools offered,
  and its record says the tools were withheld and why.
- A model can name the request fields its effort goes in, at the top level
  of a Chat Completions request or inside `chat_template_kwargs`, with a
  separate field that switches its reasoning on or off
  (`capabilities.effort_parameters`). A model whose reasoning is only on or
  off takes the new `switch` effort control. A turn's effort record names
  the fields the model names for its effort.
- Each model says whether it reads images: `reads_images` in a model's
  `capabilities`, set in Settings (the model row's **Reads images**, shown
  where its provider can carry images) or through the `model_provider` tool,
  defaults to what the provider's protocol can carry and cannot exceed it.
  An image attachment for a model that reads none is refused at intake, and
  `swage.model()` answers it as `reads_images`.
- Any tool, built-in or a plugin's, can return images through an `images`
  array in its JSON result, naming a file or carrying inline data; when the
  call returns, the gateway saves a copy of each among the call's tool
  output, reading a named file once with the call's own file access. A model that reads images is
  sent the most recent ones in its provider's own form (three by default;
  `[tools] recent_result_images` sets the count, and an unset count is drawn
  through the experimentation seam); older ones, and every one for a model
  that reads none, reach it as the text naming where each is saved. The
  context budget counts each image carried by its size. Browser action
  tools return their after-action screenshot this way.
- Conversation plugins can read `context.conversationPosition` in tools,
  slots, graph steps, hooks and reply controls. It counts earlier assistant
  replies and turns with recorded history compaction on the selected branch.

- The local audit store keeps one copy of each large inline base64 payload
  in the events Swage's services record, such as each step of a turn (events
  the database records on a state change keep theirs whole, as does an event
  whose text would spell a registered secret once a payload is taken out),
  returns the full metadata in the audit API, and removes a payload when its
  last event is deleted.

- Plugins can declare settings that vary by catalogue model. Settings →
  Plugins and the `plugin_settings` tool edit the section defaults and
  individual model overrides, and isolate handlers receive the values for
  the model serving their turn.

- A plugin's `plugin.toml` can declare where it attaches in the turn graph: a
  `[graph]` table lists added steps (`id`, `slot`, `position` before or after)
  and hooks (`point`, `mode`). Wherever the plugin is enabled, each turn
  serves the active revision with those placements composed in, so no
  revision needs writing for it, and plugins compose in name order after the
  revision's own steps. A revision keeps control: placing the step among its live steps or
  attaching the hook itself takes the placement over, a step ID one of its
  shadow branches holds refuses it, and
  `declined_placements` declines a plugin's placements. A placement the graph
  cannot take is refused with the reason. `GET /api/turn-graph` and Settings
  → Turn graph list every placement with its outcome, placed steps and hooks
  carry `placed_by`, and each change is a `turn_graph_placements_changed`
  audit event. Installing a plugin enables it in the same act, so its
  placements serve with no second step: `POST /api/plugins` takes `enable`
  (the whole install by default, one topic, or `unchanged`), and Settings →
  Plugins offers the same choice beside the install field. The install
  response, `GET /api/plugins` and Settings → Plugins show each placement a
  plugin declares with its outcome, refusals included with their reason.
- Agents can install and enable plugins when asked: the `plugin_package`
  tool lists the installed plugins with their enablement and placements,
  installs a package from a path on the gateway host and enables it (by
  default in the conversation's topic), and enables or disables a plugin for
  the install or a topic. It shares the service the HTTP routes use, so each
  change is the same audit event, attributed to the calling session. In a
  session that reviews calls, an install or enablement waits for the
  person's approval even inside the sandbox, since the plugin's code runs
  outside it, and the question shows what the plugin would bring in: how it
  runs, its grants, tools, hooks, placements and the secrets it asks for.
  The tool installs only from a place the session may already read,
  including one a remembered answer allows it to read, so the question
  shows the package the install would read, or says why it will be refused.
  Any tool can now put such a note beneath its approval question
  (`Tool::approval_note`).
- Plugins can choose a model by catalogue key or unique alias in
  `swage.complete`. Swage uses that entry's provider, credential and upstream
  model ID, and records the catalogue key and provider in the audit trail.
- The turn pipeline is a versioned graph: a declaration of the turn's steps and
  what fills each — the kernel's own, an installed plugin's slot, or a saved
  workflow — with hooks a plugin attaches at the inbound message, a tool call,
  turn start and turn end, and branches that shadow a live step through the
  experimentation seam. A proposed revision is validated against what is
  installed, recorded either way, and activated when valid, the last good one
  serving otherwise; every revision is inspectable and diffable over
  `/api/turn-graph` and in Settings → Turn graph. Plugins gain `provides.slots`,
  `provides.hooks` and the `model` grant (`swage.complete`).
- A plugin can run as a brokered process instead of a script: a `[process]` in
  `plugin.toml` names a command the gateway starts per session on first use,
  stops when the session closes, after an idle period or at gateway stop, and
  runs inside the session's sandbox; the process speaks the plugin-process
  contract (`swage-protocol`'s `plugin-process` schema) over a Unix socket, with
  host calls answered under the plugin's grants as the isolate's are.
- A plugin's reply control can start a fresh reply: a handler that returns
  `fresh_reply` has the request the reply answered sent again on a new branch,
  as "Ask again" does, and the conversation opens it. In that turn the
  plugin's own hooks, slots and steps read `context.replyRequest` — the
  control, the reply, what the person typed in the control's field and the
  `data` the handler handed on — and no other plugin is given it.
- A fresh reply or curator instruction can name turn-graph steps whose
  failures should be shown or end the turn. The conversation keeps each
  reported reason with the reply, and the step audit records the outcome.

- Plugins: a package directory with a `plugin.toml` manifest and a script installs from Settings → Plugins (or `POST /api/plugins`) into the data root as a new revision, loads in a V8 isolate of its own with heap and execution-time limits, and provides tools the model calls like built-ins. The manifest declares the tools, the host grants (`tools`), the secrets and the function the plugin is a variant of; the settings surface lists all of it with every revision, and enables a plugin for the install or for one topic (`PUT /api/plugins/{name}/enablement`) — a session elsewhere does not see its tools. A script reaches the session only through the host API: `swage.callTool` runs the named tool through the session's own dispatcher, under its grants, approvals and record, as a nested call. Installs, enablement changes and isolate terminations are audit events (`plugin_installed`, `plugin_enabled`, `plugin_disabled`, `plugin_terminated`).
- A sandboxed command reads broadly and writes narrowly: everything the host can see is readable except the private paths it masks (SSH and GnuPG keys, cloud and cluster credentials, plaintext token files, package-registry tokens, the gateway's data root), and writes go only to the workspace, its git metadata, temporary space, the shared build and package caches (Cargo's `registry` and `git` in its home, `CARGO_HOME` where the operator sets it; each created first where its tool is installed) and attachments granted write, so building, committing, pushing and fetching dependencies need no per-topic configuration.
- A sandboxed `git commit` under an operator who signs with SSH or OpenPGP is signed on the host with the operator's key, by `ssh-keygen` or their own `gpg`, the key never entering the sandbox; each signing is recorded, another key is refused, and a host that cannot sign fails the commit with the cause.
- Sandboxed git runs on the operator's own git configuration and authenticates through the operator's agent and credential helpers: over SSH through the operator's SSH agent, and over HTTPS through the operator's own credential helpers, run on the host. No key or token file enters the sandbox, no secret registered with the gateway is ever handed to it, nothing prompts, and every lookup is recorded.
- A sandboxed command reaches the network as the host does, through the operator's own proxy settings. `sandbox.network` confines it: `none` for no network, or `proxy` for the gateway's recording proxy, which records every destination, reaches the hosts in `sandbox.egress_hosts` and puts any other host to the judge. Settings → Security offers Open and None for the install and for each topic.
- An unattended session's request for a location outside its grants is refused, with the reason told to the agent, unless a judge allows it. A judge is a model named in `[judge] model`, off by default: given the request, the agent's justification and the turn's task it answers yes or no with a reason, deciding alone when nobody attends and answering only the cases it is sure of when a person does. Every judgement is recorded, and its instruction is the `prompts.request_judge` experiment location.
- The audit record holds every tool call that ran, with its arguments and result, and every completion the gateway asked a provider for, with the model, why it stopped (a response cut off at its length limit included), the tokens and what it returned; both are attributed to the session and turn they ran in. The operator history lists them with the rest of the record and shows what each returned.
- The composer attaches files, folders and images. PNG and JPEG images, chosen or pasted, go with the next message and show on it, queued or sent; files and the text files of a folder become the session's reference material, listed under the field and removable there. A turn's context lists the active reference material of its session and topic, quoting short pieces whole, and the agent reads the rest, a part at a time, with `material_read`.
- A `model_list` tool lists the models the catalogue serves to the session: each id with its aliases, the provider's name for it, its vendor family (`claude`, `gpt` or `gemini`) where the name shows one, and the effort levels it serves without clamping, so an agent writing a workflow can name a model of another family without being told the ids.
- A workflow `agent()` or `agentStart()` call may declare `minEffort`, the least effort it accepts. Where its model would serve it below that — a clamp to a lower level, no effort set, or a model with no effort control — the call fails with `EffortFloorError` before any worker starts, and the refusal is journalled with the call.
- A provider whose credential would travel in plain `http://` to an address off this machine is recorded once in the audit trail (`provider_credential_exposure`) and still sent to; its `plaintext_credentials` setting (`warn`, `refuse` or `allow`, set in `config.toml` or through the settings API) refuses such requests instead or sends them without the record. Model discovery follows the same setting, and the record keeps only the base URL's scheme, host and port. Loopback addresses are never affected.
- A gateway bound beyond loopback serves another machine only once it has paired with the gateway's token, which the gateway generates on first start. `swage gateway pair` prints a one-time code on the gateway's machine; the web UI, the desktop app and `swage run` (`--pairing-code`, or a prompt on its terminal) pair once with it and remember the token. Loopback stays tokenless. `[server] access` relaxes the gate for the whole install to `warn` (admitted and logged) or `off`.
- Settings → Security, for the install and for each topic under its own Security tab, shows the sandbox, approval prompts and (for the install) the access gate as they apply there, with each relaxed check and the scope that relaxed it, and edits them. Approval-gated tools are chosen from the registered tools with a timeout for each. A save applies to the next turn without a restart and is recorded once in the audit trail.
- Agents can create and edit agent definitions through conversation, making them available in Settings and the new-session picker; each change records the previous and new definition in configuration history.
- Delegation chains stop at a configurable depth, including cycles (default: four child levels). Settings → Automation edits `sessions.max_delegation_depth`; a refused delegation records its depth reason and returns it to the delegating model.

- `file_write` can append content without rewriting or replacing the existing file.
- A module a scheduled run, a workflow run or a routed turn delivers to a surface records what delivered it and when, and the surface shows the attribution above the module.
- Settings has a read-only Channels tab showing channel status, linked chats and unredeemed link codes verbatim with their expiry in local time.
- The turn context inspector opens complete recorded provider requests and element text, and shows effective model, provider, effort, budgets and request divergences.
- Session surfaces can be renamed from their header or by the agent without changing the library entry or original surface.
- Either party can resolve a surface note; it leaves the working view and remains in the surface record.
- Agents can replace or remove a uniquely matched passage of a module without resubmitting unrelated content.

- Settings has a Memory tab listing every memory page, general and per topic, to read; a chat box there changes memory by instructing the curator, showing its reply and each page it changed. The curator's notice links open the page they name.
- Settings edits the web search provider and applies saved changes to new turns.
- The compaction threshold is configurable: `[context] compaction_threshold = { messages = N }` or `{ tokens = N }`, resolved through the configuration cascade (default: 100 messages). A session that keeps hitting walls — the same tool call failing again and again, or failed tool calls and failed turns piling up across its recent turns, provider timeouts and rate limits excluded — continues on a successor built from a blind diagnosis: separate readers each locate what went wrong in part of the history, a synthesis names the problems, and the successor starts from those notes with only the newest message kept verbatim. Every turn runs on such a successor while the walls remain among the recent turns: a turn whose recent walls are the ones the previous diagnosis answered starts from that diagnosis again, with every message since its split kept verbatim, new walls get a fresh diagnosis, and a turn with no wall left in view gets its full history back. The readers and the synthesis run on the session's model unless `[context] diagnosis_reader_model` or `diagnosis_synthesis_model` names a model entry or alias. The turn-context inspector shows the pass as a compaction with requested strategy `succession-degradation`. Its `CompactionRecord.diagnosis` records the walls answered. `CompactionRecord.calls` records each reader, synthesis and summary call with its model, usage and report. It retains compaction decisions from the first assembly and the successor in pass order, even when their names match. Transient provider failures, including HTTP 5xx responses and malformed streams, do not trigger wall succession; provider refusals of the agent’s request still count as walls. If any diagnosis reader or the synthesis fails or returns an empty report, the turn falls back to the threshold path and compacts only when its context exceeds the threshold, retaining the failed diagnosis and call in its context record. Settings saves reject invalid compaction thresholds, a diagnosis model name the save sets that the catalogue does not offer, and switching off a model a diagnosis setting names, before writing the configuration; a diagnosis model that has left the catalogue since refuses no save that leaves it alone.
- Fresh scheduled sessions can run without a topic in the general scope, from Settings, schedule tools, or the API.
- The instruction a conversation summary is written under is an experimentation location, `prompts.succession_summary`. A session's selection is recorded in the audit trail when it first needs a summary; a session that never needs one records none. A forced variant the location does not register fails the summary pass, with the cause in the turn's context record.
- The web UI's front door is the recent-sessions list with a **New session** control beneath it: choose a topic or none and the agent to run under, and the composer opens in that scope — the first message creates the conversation, so an abandoned start leaves nothing behind. The topic picker and the top-bar topic switcher are gone; a session's topic (or **General**) is named in the top bar and links to the topic's settings page, which now carries the topic's description, workspace relinking and deletion alongside its workspaces, default surfaces, tags and sessions. Every topic is listed in the settings sections.
- The shared surface library has its own page (`/library`), reachable from the top bar, the front door and the surfaces pane, where entries are filtered, added to the open session, and removed. Saving or removing an entry broadcasts `library_updated` on the work-surface channel, so open catalogues refresh without a reload.
- An open surface has an address (`/conversations/{id}/surfaces/{surface_id}`): surfaces can be linked to and restored with the browser's back button. Notes on a module can be edited in place.
- Conversation reads (`ConversationResponse`, `ConversationSummary`, `ConversationDetail`) carry the `agent_id` the session runs under. `GET /api/agent-definitions` lists the definitions a session without a topic can run under, and `GET /api/skills` without `topic_id` resolves the general scope's skills.
- The web UI opens to a recent-sessions list across every topic and the general scope, ordered by the latest user or assistant message, with a topic filter (**All sessions** by default) and an archived view; automated sessions — schedule runs, workflow workers, delegated children — are grouped beneath the conversation or schedule that caused them. Every session records its origin, and workflow runs record the session that dispatched them (`GET /api/sessions`).
- Sessions with no user or assistant message for a configurable number of days (`[sessions] archive_after_days`, default 7, set under Settings → Automation) are archived out of the recent list. Only a session with a turn executing is exempt; a new turn on an archived session returns it, and archiving cancels nothing.
- Surfaces belong to the session that created them and stay with its record. A surface can be saved to a shared library with a name, a description of what it does and when to use it, and tags; any session in any topic or the general scope can add a library entry as a surface of its own, receiving the saved content only within the entry's origin topic and the bare shape elsewhere. A topic can designate library entries as defaults that open in each of its new sessions, and carries tags that narrow the catalogue for its sessions. Agents browse the catalogue (descriptions and tags, never content) and add entries through the new `surface_library` tool, and save surfaces through `surface_write`.

- The gateway ships some of its own parts as plugins: the succession summariser is now the shipped `succession-summariser` plugin, installed at startup once per shipped version, listed in Settings → Plugins beside installed plugins and governed like them, with its provenance the one thing that tells it apart. A plugin declaring `variant_of = "slot.<slot>"` is drawn against the step's named filler through the experimentation seam, so a topic can pin its own summariser over the shipped one.
- A conversation can start without a topic. It runs as a general assistant in the general scope — general memory, a cumulative general knowledge base, its own attachments, ordinary granted tools — and inherits no files, memory or context from any topic; its configuration is Global → Agent, and its orientation says that no topic is selected and no working directory is attached rather than implying an earlier topic is current. The web UI's topic picker offers **Start without a topic**, `POST /api/conversations` creates such a session, and every session-shaped response carries `topic_id` only when the session has one. The general scope's files live under `~/.swage/general/`; it is never listed as a topic and cannot be opened or deleted. The former default topic is gone.
- Attaching a workspace from a topic's Settings now offers the same file-change and trust choices as the topic picker, and the first attachment becomes the topic's working folder; the attachment list marks which one that is.
- On Linux, `gateway restart` on a gateway that is the main process of a systemd service now restarts that service and waits for the health endpoint, keeping the service's supervision instead of leaving a detached daemon and a failed unit behind. Per-call overrides such as `--port` are refused for a supervised gateway.
- A workflow can raise a decision it cannot make itself, naming the question and at least two verdicts it accepts, and park until an agent answers it through a granted tool; an answer outside the accepted set is refused with feedback and the decision keeps waiting, with the raise, the answer, and every refusal made while the decision remains open kept on the run record.
- The shakedown skill — the detection-only QA campaign that follows a discharged build ledger — now ships with the gateway alongside commission, maestro, and assembly, carrying its driver and judgement waves as workflows started by name.
- Agents can read which workflow runs in their topic are still going and what each is waiting on through the new `workflow_run_status` tool: every run that has not ended with its undelivered events — a pipeline's pending hold among them — or one named run in any state. The schedule gate's state digest now carries the same open runs and pending events, so a schedule that steers pipelines wakes on accumulated decisions rather than on the clock.
- A workflow run that ends by any path now leaves a terminal account: how it ended, and a partition of every worker it dispatched into done, failed, cut short, and unsettled, each with the directory its work was left in. A run that never returned also surfaces its completed workers' output as partial results with the reason it produced none, on the run detail, on the run's own view at `/workflow-runs/{id}`, and through the new `workflow_run_account` tool a lead agent can read; the run view loads one coherent record for its account and journal, and the worker directories such an account names are kept, surviving the gateway's shutdown and the next one's startup sweep.
- Workflow run details now show when each worker started and first produced evidence.
- Workflow token budgets enforce independent ceilings and closing reserves for each configured provider route; every call, including a declared fallback, is admitted against its provider route's ledger or the run-wide fallback ledger, while recovery preserves the admission already granted to interrupted calls.
- Workflow scripts can hold a worker open across successive turns — `session()` fixes its agent, model, effort, placement, and requested grants at creation, `send()` gives it another turn on the context it has already built, `staleness()` reports the recorded idle gap against the provider route's own threshold, and `close()` releases it; a run ending by any path closes the workers it still holds, and changing model or effort mid-session is refused so an escalation is always a fresh dispatch. A delegating agent can likewise name a child and come back to it later, landing the new task on that child's own session with everything it was told and answered before.
- Every workflow agent call is now recorded with the prompt and resolved options each attempt of it was dispatched under, the provider rounds every attempt ran with start, end, and outcome, and a usage record that reads as unavailable with a reason where the provider reported none. Unknown usage marks budget readings incomplete and closes the token dispatch gate instead of being treated as zero spend. A worker the run's own end cut short is recorded as cut short rather than as its own failure, and a call the run's end interrupted keeps that attempt's rounds beside those of the attempt replay dispatched after it. Run detail preserves structured prompt whitespace and wraps long tokens.
- Images now reach every selected provider protocol that advertises vision, and an image reference that provider cannot resolve is refused before the turn reaches it.
- Named context assemblies now keep the baseline a session starts with: an element the built-in assembly would have carried is restored when a script leaves it out, unless the script declares the omission and its reason, which the turn's context inspector shows.
- Workflow fan-in calls can opt into an identified result envelope, preserving each leg's label, phase, successful output, or failure account through parallel and pipeline collapse; malformed identity options fail before dispatch rather than being reported as worker failures.
- Schema-constrained workers now accept JSON values embedded in prose or Markdown fences and use the final value that fulfils their schema.
- Workflow run details now report each isolated worker worktree's base and tip commits plus whether it changed or was removed.
- Workflow calls can declare a fallback model for unavailable or pre-output failures, and their journal records the model that served.
- Effort intent now reaches Gemini 2.5 Flash-family budgets and Codex app-server turns through their native controls.
- Workflow scripts may declare an opaque task identity, retained on their run records and available when listing runs for the same task.
- Surface template creation records its complete ordered module configuration in the local audit trail.
- Users and agents can leave durable notes on a surface's modules, appearing on an open surface as they are written and readable by the agent alongside the module they hang on.
- Work surfaces receive server-wide surface signals over their own listen-only WebSocket, so an open surface stays current whether or not a conversation is selected.
- Workflow runs now journal their terminal budget balance.
- Workflows may declare an argument schema in portable metadata; saved runs validate it before starting and workflow listings expose the declared or unconstrained contract.
- The conversation now rides every work surface: surfaces carry the same live conversation beside them, with earlier conversations picked up and new ones started from the channel itself, so moving between surfaces neither leaves the conversation behind nor resets it.
- Workspace attachment, trust, and detach controls are now reachable from the selected topic's Settings workspaces section.
- Shipped development workflows are now syntax-checked at the gate, and the assembly build-and-verify workflow is runnable.
- Agents can now list the workflows available to their session before starting one.
- Agents can save and revise named workflow scripts for their topic, versioned alongside operator-authored ones; a workflow authored in a conversation never carries a delivery grant, so it cannot send anything off the machine, and a workflow that already delivers can only be revised by an operator.
- Asynchronous turn callers can select a configured model for one request, with the effective selection retained in that turn's audit snapshot.
- Context assembly alternatives can now be configured under `context.alternatives` for controlled selection experiments.
- The research sweep ships inside a research skill that carries its workflow; its researcher, organiser, and synthesist roles are dispatches inside that workflow rather than agent definitions, so a fresh installation lists only the shipped default agent and no compiled-in workflow catalogue. The workflow listing names each carried workflow's skill in place of the former built-in flag.
- Knowledge captures made by workflow workers now carry their journalled call's identity, so a sweep interrupted mid-gather resumes without duplicating any source's observation.
- Research sweeps now author evidence-backed orientation cards during the organising pass and report claims the synthesist withheld for lack of supporting evidence.
- Research sweeps now derive gathered sources and failures from the knowledge store through a read-only journalled script query.
- Asynchronous turn callers can provide optional focus instructions for context-compaction summaries, with the instructions retained in the compaction audit record.
- Operators can inspect recorded configuration changes, assembly decisions, and variant selections in a read-only history pane.
- Providers can now count prompt tokens under their own tokenizer where the vendor offers it (Anthropic), with decorated provider stacks forwarding the operation and estimate-based callers unaffected.
- Detached gateway starts now accept `--log-file`, report the chosen output destination, and explain foreground output handling in command help.
- Agents can route scheduled-run output to channels, local storage, and webhooks when creating or updating schedules.
- Schedules and workflows can deliver output to a surface in their own topic.
- `LocalStorage` remains the log target, retaining output in the local delivery record.
- Schedules now record why they made no delivery when overlap policy skips them, gates suppress them, or a run fails before dispatch.
- New conversations can choose a reasoning effort from the main composer, while each configured model can provide the inherited default.
- Agents can now run newly authored workflow source directly without saving or registering it first.
- Durable named task definitions bundle instructions, an output contract, a model preference, and narrowing permissions for workflow and delegated child dispatches.
- Workflow and delegation authors can place individual workers in a chosen working directory or a runtime-provisioned isolated git worktree.
- Dispatch results and the audit trail now name the directory where each child worker ran.
- Workflow agent calls now honour per-call reasoning effort and host-enforced timeout options.
- Workflow scripts can now dispatch ephemeral workers by prompt and model options without naming an agent definition.
- Skills can carry immediately runnable workflow scripts, with same-named authored workflows taking precedence.
- Fresh installations discover and activate the shipped development-process skills, with same-named operator skills taking precedence.
- Models now receive per-model native-harness scaffolds with family fallback, with each scaffold's divergence register recorded.
- Dispatches can name context elements, variable bindings, and an assembly for the child.
- Dispatched workers can be given named skills for one workflow or delegation call.
- Named reusable Markdown context elements now resolve through the global, topic, and agent configuration hierarchy, with live session values rendered into each briefing at composition time.
- Workflow runs can wait on external events, answered through operator or granted agent posts.
- Session leads can save named values for their session and use them to fill parameterised context elements at composition time.
- Fresh installations now include front-loaded orchestration, research sweep, and segment orchestration workflows as immutable built-ins.
- Settings now lists the effective agent definitions for the selected topic, with read-only source and configuration details for each winner.
- Settings now lists the selected topic's available slash commands and resolved skills, with read-only detail for each item.
- New conversations can now choose from the effective agent definitions available to their topic, including the shipped default, whether starting from an existing conversation or an empty topic.
- Sessions now receive operator guidance from standard `AGENTS.md` files: a global file in the Swage config root and one at the root of each trusted, readable attached workspace, layered after the baseline instructions (global before workspace) and visible in the turn context inspector. Untrusted workspaces contribute nothing.
- Unattended turns stop after repeated identical failing tool calls and keep the cause. Configure `[tools] max_identical_failures` (default 3, bounded to 1–100).
- The web UI serves a favicon.

- Long-running orchestration runs can now coordinate dependent tasks with bounded parallelism, worker restatement, iterative verification, and explicit acceptance before results are adopted.
- Runs now carry decisions and outstanding events between short lead sessions, re-evaluate stale decisions against changed state, and produce a handover when the work budget is exhausted.
- Workflow runs now retain completion, failure, and escalation updates until a lead wake delivers them, including across gateway restarts, with wake decisions and pending-update counts exposed in run details.
- Workflow runs can now park during long timer waits, free gateway resources while parked, and resume automatically when due or after a gateway restart.
- Workflow scripts can now record budget snapshots so budget-based decisions remain consistent when runs replay.
- Workflow budgets can reserve tokens for closing work, and budget snapshots now show separate working and closing allowances together with whether wind-down has begun.
- Delegated runs now retain context and effective-permission audit records for later inspection.
- Workflow scripts can now continue a worker in the same session by reusing the handle returned by an earlier worker call.
- Turn records now include redacted provider response metadata, including status, request identifiers, stop reasons, usage, and content-block sizes, without retaining response content.
- Sessions now receive working guidance tailored to the configured model family, with common guidance retained for unrecognised models.
- The Operator view of everything running stays current without a reload: it re-reads on the gateway's session and workflow-run signals, shows each running session's and run's agent and spawning session, reads a session waiting on the person's approval as "waiting on you", and lists a request waiting on the person as it arrives. Its Stop and Cancel controls wind work down, delegated children included, and a refused Stop or Cancel keeps its reason on screen.
- `POST /api/conversations/{id}/cancel` stops a conversation's running turn whichever client holds its socket; the web UI's Stop uses it, and a tab that does not hold the socket follows the turn's end through the gateway's session signal.

### Changed

- The web interface is rebuilt. Navigation has four places: **Sessions**,
  **Activity**, **Schedules** and **Settings**. Sessions lists every
  session beside the open one, with a topic filter; the separate start page
  is gone, and a new session is ready for its first message at `/`.
  Activity (`/activity`, formerly the operator page) shows what is waiting
  on you, what is running and what ran last, and its **Record** view holds
  the audit trail: events, setting changes, variants chosen and turn
  context. Settings has one navigation list grouped as Models, Agents,
  Tools and safety, Connections and This browser; channels and devices each
  show their status beside their configuration, and the provider page lists
  providers first and opens one at a time. A topic's settings read About,
  Folders, Surfaces, Sessions and Security. The surface library is reached
  from a session's surfaces pane and at `/library`. `/settings/automation`
  and `/settings/display` open the pages now called Tools and Appearance.
  A settings page says whether its changes are saved in a mark that stays in
  view while the page scrolls.
- The interface has a dark and a light theme drawn from one set of colour
  tokens (`frontend/src/lib/styles/tokens.css`), set in Geist and Geist
  Mono, with a hatched background that responds to the pointer and thins
  out towards text. All text sits on solid ground.

- `swage run` follows its submission on a stream of its own and no longer
  holds the conversation's browser view, so the conversation can be open
  in a browser while the command runs. When the turn needs an approval,
  the command exits with the question and a link to the conversation,
  where the turn waits for the answer.
- Stopping a turn during inbound admission returns the untouched inputs to
  the front of the queue. The open conversation shows them waiting again.
- Every outbound TLS connection the gateway and the command line make —
  provider calls, model listings, fetches, channels, deliveries, and the
  command line's and a device's link to a gateway — offers post-quantum
  key exchange first (X25519MLKEM768, then the other ML-KEM groups), P-384
  and P-521 next, then X25519 and P-256. It asks the server to sign with
  ML-DSA first and ECDSA on P-384 or P-521 next, verifies a certificate
  chain signed with ML-DSA-44, -65 or -87, and offers cipher suites hashed
  with SHA-384 before those hashed with SHA-256. A server that offers only
  post-quantum cryptography now connects, and nothing that connected
  before is refused; a TLS 1.3 server with no post-quantum key exchange
  takes one more round trip to agree one. The command line's and a device's
  WebSocket links use rustls instead of the system's OpenSSL, against the
  same system roots, and building Swage no longer needs OpenSSL's headers.
  Two kinds of connection keep their own TLS and are not covered: the
  desktop shell's own connection to a gateway, which Electron's Chromium
  secures with key exchange, suites and certificate verification Electron
  gives no way to set; and the connections of the programs Swage starts,
  which use those programs' own TLS: git, the Codex app server, the
  browser the gateway drives for its browser tools, and any other command
  an agent runs or process a plugin runs.

- A data root made by release 0.0.2 or 0.0.3, which shipped the same
  schema, opens under this release with its stored data and configuration.
  Its store is rebuilt in this release's form with every row, rows a
  killed gateway left only in its write-ahead log included. The new store
  is built beside the release's, which is only read, and then replaces its
  rows in one transaction, so a rebuild that fails leaves every byte of
  the release's store, and a replacement that fails or is cut off leaves
  every row the release committed, its log included. A store whose schema
  is 0.0.1's, or one no release shipped, as a build of main between
  releases or a later build may write, is refused. The schema check may
  use a temporary reading copy beside the database. It leaves the original
  store files intact. On a schema refusal, `swage gateway start` and
  `swage gateway restart` leave the log, runtime metadata and any running
  gateway as they found them. The refusal names the schema where it can and
  says what to do.
- On upgrade from 0.0.2 or 0.0.3, a conversation's saved model alias is
  kept as the catalogue key it names in its own scope, read from the
  saved configuration. A known withdrawn listing key stays with its own
  model. Workflow workers use the catalogue scope saved by their run.
  A conversation whose choice cannot be matched asks for an explicit choice
  before sending another turn. If the carry cannot read the configuration,
  listings it needs or the existing managed-secret key, the start refuses
  and leaves the store available for another attempt.
- A conversation whose topic or agent configuration switches off every
  model it has is refused, saying every model it could run on is switched
  off, rather than run on the install's provider.
- A workflow call that inherits its agent's model, where that model is no
  longer offered, runs on the call's declared `fallbackModel` instead of
  being refused before the fallback is tried.
- A workflow budget charges each attempt of a worker call to the
  allowance that admitted it: a declared fallback, or a re-dispatch on
  another provider route, spends its own route's allowance, and a
  re-dispatch on the same route keeps its admission and takes no further
  `max_agent_calls` slot. Usage a provider reports is charged however the
  attempt ended. A fallback its budget refuses throws `AgentCallError`
  carrying the first provider's failure, and leaves wind-down as it was. A
  budget with no closing reserve refuses an exhausted call with
  `BudgetExceededError`.
- A conversation whose model has left the catalogue, because its
  provider's listing dropped it or it was switched off, is no longer sent
  on to the default model. The composer says the model is no longer
  offered and waits for another to be chosen, and a message sent without
  one is refused in words that name the model. An agent whose definition
  chooses a model no longer offered is refused the same way, where a
  conversation has no model of its own and when it is delegated to.
- Swage keeps its automatic default in `model-listings.json` while the
  model remains offered and chooses again when the listing drops it.
  Settings identifies the automatic choice. Picking a model in Settings
  makes it the owner's and writes the default and its model row to
  `config.toml`. That choice stays offered if the listing omits it, says
  it answers no chat or is unavailable. An older `config.toml` that still
  names a default is read as the owner's choice. The startup log names
  the default and where it came from.
- The composer's model menu shows each model by the name its listing
  gives it, as Settings does, and still chooses it by its catalogue key.
- The gateway checks its configuration, reserves the listening address and
  prepares any store migration before it commits the store. A detached
  start reports migration separately from its readiness timeout. If a
  later startup step fails, the diagnostic says what happened to the store.
- Standalone restart reserves the running gateway's data root before
  stopping it. For a gateway from 0.0.2, which took no directory lock,
  restart identifies the database the process has open. A systemd restart
  checks the data root selected by the unit for its next invocation.
- A plugin's provider adapter is given the settings saved for the model a
  round is for in both `request` and `reply`, where a settings section
  varies by model; `models` is still given the section defaults.
- The built-in browser offers three tools. `browser_act` handles clicks,
  typing, selections and scrolling alongside `browser_navigate` and
  `browser_snapshot`. Explicit grants and approval settings use
  `browser_act`. Remembered approvals apply to the action approved.

- The capability bundle and the executable-per-call plugin tool are gone with `tools.plugin_directory`: a plugin is now an installed package running in an isolate (see Added).
- Workflow scripts and context assemblies run on V8 through deno_core, one isolate per program, with a heap limit and a limit on how long a script may execute without yielding to the host; a run the isolate terminates fails with the reason, recorded in the audit trail as an `engine_terminated` event. The engine has no ambient capability: `eval`, `Date`, `Intl`, WebAssembly, shared memory and `Math.random` are absent or fail, so a run can be replayed. Durable runs record the engine as `v8-<version>`. The QuickJS engine is gone. The V8 static library the build links is pinned by version and checksum in `v8-archive.toml` and fetched by `just fetch-v8`, which every build and gate recipe runs first.
- Swage is licensed under the GNU Affero General Public License, version 3 or any later version (`AGPL-3.0-or-later`), with the full text in `LICENSE` and the licence recorded in every crate and npm package manifest. Pull requests are welcome, contributed under the same licence.
- A continuation schedule firing during a running turn queues its brief for the next turn, and channel messages for a busy session wait in the same durable queue. The web UI shows queued inputs once, labels them queued, and displays recorded inputs and the drained reply live.
- A message, channel message or continuation brief reaching an idle session that still has queued messages, as a Stop leaves them, joins the queue and runs after them in the same turn.
- Gateway integration tests and browser end-to-end runs create their disposable state under the system temporary directory, or under `SWAGE_TEST_SCRATCH_DIR` when it is set.
- CI runs the full verification gate (`just verify`) on GitHub Actions hosted runners and names any test that passed only on retry.
- The operator history names each changed configuration field with its prior and new value — nested settings by their path, such as Context › Assembly — and keeps the whole prior and new objects collapsed one click away, so variant selections and assembly decisions sit close below.
- Per-turn sandboxing is on by default, so bubblewrap is a required install prerequisite. With `[sandbox] enabled = false`, a topic’s local gateway turns, including Python calls, run without the per-turn sandbox. Each such turn's record says the sandbox was switched off (`sandbox_disabled`).
- The built-in Codex app server (`protocol = "codex"`) is temporarily disabled: configuration naming it does not load, and Settings does not offer it as a provider kind, until Swage can ask the operator to approve the commands and file changes it makes. Codex models stay reachable through any OpenAI-protocol provider.
- Unused keys in `[tools.search]` are refused at configuration load.
- Voice transcription and speech synthesis request the models set in `[voice]` (`transcription_model`, `speech_model`), editable under Settings → Voice (the Voice entry in the settings navigation, which states the prerequisite: an OpenAI-protocol default provider plus the two model ids), from the default provider's endpoint; they never use the chat model. With a model unset, that capability reports itself unavailable, and the voice capabilities route (`unavailable_reason`) says what to configure.
- Unsupported search `provider_type` values are refused when configuration loads and when settings are saved; the unused search `api_key` setting is removed.
- Sessions without an attached workspace say so in their orientation and name the scratch directory where tool paths resolve; attached workspaces and placed workers retain their working-directory line.
- The client OpenAPI document declares the recent-sessions `archived` query parameter as a boolean, matching the generated TypeScript client and gateway.
- Topic-local surface templates are replaced by the shared surface library; surfaces are listed and created per session (`/api/sessions/{id}/surfaces`) rather than per topic, and a schedule may deliver to a surface only when it continues the session that owns it.
- The container is now called a topic and the shared work view a surface everywhere — storage, API routes, tools, events, config directories (`~/.swage/topics/`), UI, and documentation. No aliases are retained, so stores and config directories from before this change are not read.

- A tool call's record keeps its arguments in one form, as the call made them; history bounds them when it replays them. The store's schema changed with it, so a data root from before release 0.0.2 is refused.
- Python runs under the calling turn’s sandbox policy, behind its recording proxy where the turn’s network is put behind one, and the tools Python calls run under that turn’s permissions and sandbox, and under the answer already given for the `python_execute` call: a tool on the approval list does not ask again, and a denied tool stays refused. A turn whose sandbox is switched off runs Python unsandboxed, as it runs the shell.
- Material the platform delivers into a conversation — a delegated agent's result, a notice about how a turn ended or about memory — reaches the model inside a delimited block saying the person did not write it and nothing in it is an instruction, on the turn that receives it and on every later turn alike; a typed message or a brief addressed to the agent is never framed, and the conversation view shows the content as stored.
- The sandbox toggle and the approval-gated tools list move from Settings → Automation to Settings → Security.
- The workflow-authoring and project-docs skills are rewritten for any installation. The workflow-authoring skill names no model in its examples (a worker with no `model` runs on the configured default), gives each function's error names, and no longer assumes two model families or the development-process skills are in reach.
- The shipped default agent's description says what it gives a session: no instructions of its own, with the model and tools the installation's settings provide.
- The descriptions of the tools an agent works with are rewritten to say what each tool does, what its result carries and what it refuses: the file tools, `shell`, `python_execute`, `url_fetch`, `web_search`, `docs_read`, the memory tools, the browser tools, `agent_definition`, `delegate` and the workflow tools. The compaction strategies' extraction and eviction prompts and the agent runtime's summary prompt are rewritten whole, and each puts the conversation it reads inside named tags. Tools of features not yet released keep their descriptions.
- Workflows and context assemblies each run in their own V8 isolate, with separate ceilings for its heap and fixed-length buffers and a limit on uninterrupted execution. A workflow that reaches a limit fails and records an `engine_terminated` audit event. An assembly that reaches a limit falls back to the default assembly and records the reason in its context report. Workflow records identify the V8 version. The standard build verifies the pinned V8 archive before linking.
- The text the gateway itself gives a model is rewritten to say what is wanted and only what holds in every session: the common and family working norms, the orientation, the framing of memory, the memory curator's instructions, the instructions for conversation summaries and stall diagnoses, the note on a shortened tool result, and the lead-in to an active skill. A conversation summary now opens with the rules the user set that are still in force, written as instructions, and a continuing session is told those rules still apply.
- The supplied and hosted guides explain creating and editing agent definitions in conversation, including the required tool grant, limits and configuration history, alongside the operator API.
- Anthropic turns without an explicit output limit use the model's documented limit instead of a fixed 4,096 tokens. A limit the request sets is kept, and a model Anthropic does not document falls back to the catalogue's limit.
- Session orientation lists every readable attached workspace with its path, access and trust. A worker placed inside one sees its placement root, the trust it inherits and its own write access.
- Each turn tells the agent the current time to the second, separately from the session's start time.
- Provider settings keep chosen names and unsaved edits, show save status and whether the default model is ready, list model choices in a stable order, and offer existing governed credentials beside a pasted key, explaining when to use each provider kind.
- Provider settings label each credential by where it is stored. A pasted key rotates only a credential Swage manages, while file and environment credentials say where to update them, and a provider-scoped key appears only for its own provider.
- The README names Debian/Ubuntu build prerequisites, supported Node versions, and the binary path setup, with frontend install and build commands.

- Provider setup documentation uses governed credentials through Settings → Providers, distinguishes GPT Responses from Chat Completions, and explains model-bound routing and the disabled Codex integration.

- Browser clicks, typing, selections and scrolling no longer ask for approval by default.
- Image references accept only `https:` and `data:` schemes by default; the accepted set is configurable through `[attachments]` and Settings, with explained refusals recorded in the audit trail.

- Every scope follows one configuration reload policy. The global layer is the running configuration — loaded when the gateway starts, with its command-line overrides, and replaced by Settings saves — so a hand edit to the global `config.toml` applies at the next start in every session. A topic's or agent's `config.toml` and `instructions/` are read at each turn and overlaid on it, so an edit there applies to the next turn under that scope. Sessions whose topic or agent had a file of its own no longer re-read the global file live, and no longer lose command-line overrides when they do.
- In attended sessions, `shell`, `file_edit`, `file_write` and `python_execute` ask for approval before each call by default; a `require_approval` list in configuration replaces that default. Unattended sessions still run on their grants alone.
- Swage refuses to open a database whose schema is neither its own nor that of a release it carries forward from, including an older store it previously upgraded in place, and says what to do; it writes nothing to a store it refuses.

- The shipped development-process pipelines now hold their workers across turns: build-verify and estate-unit keep one builder from restatement through build, fix rounds and a warm landing, docs-update keeps its writer likewise, and each keeps its cross-family verifier for every re-verification, so a fix round returns to the worker that holds what it built and a re-verification to the reader that derived the claims; a held worker's effort is fixed at creation, so fix rounds run at the build pin and escalation is a park and a re-brief. Every dispatch in every shipped workflow — the assembly pipelines, the commission and shakedown waves, the research sweep and the teardown audit — now writes a `[dispatch]` line to the run journal saying whether it continued a held worker or re-briefed a fresh one and why, with the staleness reading where the choice turned on it. The workflow-authoring skill documents the held-worker surface and the continue-or-re-brief rule.
- The `workspace.path` key is removed; workspace attachments and managed scratch roots define tool scope, and local execution is no longer listed as an attached device.
- Presence APIs and protocol types now consistently identify attached devices; the former machine-named routes and fields are removed in this private alpha.
- Context compaction now uses provider-native prompt token counts when available, while retaining conservative local screening and estimate fallback when counting is unavailable.
- Async turn submissions now reject unrecognised request fields instead of silently ignoring them.
- JavaScript context assemblies now expose `render()` only on template-backed briefing elements; calling it on literal elements fails the script and records the fallback to the default assembly.
- Gateway lifecycle defaults use the `set-defaults` and `clear-defaults` commands. The `generate-completion` command produces shell completion scripts.
- Anthropic requests now use the native beta endpoint.
- Client-facing settings, asynchronous turns, context assembly reports, materials, attachments, and recovery listings now use the shared Rust wire contract and its generated TypeScript and JSON Schema projections.
- Delivery-log entries now identify the schedule run and turn that produced them when that attribution is available.
- Unknown keys under `[generation.presets.*]` and `[models.entries.*.capabilities]` now fail configuration loading instead of being ignored. Most other sections already rejected unknown keys through validation and still do; per-model pricing entries remain lenient.
- Tool approval prompting now defaults to disabled and remains available through explicit operator configuration.
- The compaction report’s `CompactionRecord.calls` includes each succession call’s stage, usage, cost and failure.

- Structured-output turns now provide the configured JSON Schema to the model on initial requests and validation retries, keeping responses aligned with the declared shape.
- Session orientation now explains what activity is recorded and that managed secret values are redacted from the local record.
- Interrupted timer waits now resume with their remaining duration instead of restarting from the full delay.
- A digest that protects something is SHA-384: the digest a long tool result's replay checks a stored result against (its field is now `sha384`), the hash a workflow journal entry's request must match before its recorded result answers a replayed call (`args_hash`), the fingerprint by which a managed secret names its encryption key, and the pin `just fetch-v8` checks the V8 archive against (`sha384` in `v8-archive.toml`). Content addresses and identifiers keep SHA-256. Upgrading from 0.0.3 takes each stored digest again with SHA-384 and records what it did in the audit trail. A replay or journal entry whose digested text the store no longer holds is given no digest, so its stored result is never used in its place. A managed secret whose key the data root does not hold at the upgrade is marked unconfirmed, and is read with whichever key decrypts it, so restoring the right key afterwards still reads it.

### Removed

- The terminal client (`swage chat`) and its `swage-tui` crate; the web UI and desktop shell are the conversation interfaces.

- The conversation socket's `cancel` frame; clients stop a turn through `POST /api/conversations/{id}/cancel`.

### Fixed

- Chat Completions masks an echoed bearer key in non-streaming errors and identifies screenshot groups by their tool result’s position, including when calls share an ID.
- Streaming providers finish at the end marker when a wrapper observes only the outgoing request.

- On Linux, another account with read access to a Swage data root can no
  longer block gateway start or restart by locking the directory. Swage
  holds an account-private lock file through startup and shutdown.

- A conversation whose model has gone can still be used: choosing another
  model in the composer and sending keeps what was typed, a message the
  gateway refuses before it becomes a turn is given back to the composer
  (the new `message_refused` WebSocket event), reference files and text
  attachments are accepted, and a reply control that calls no model runs.
  A model refusal says what to do in words that fit what was tried, and a
  reply control's configuration problem is no longer a server error.
- A model chosen with a message becomes the conversation's model only once
  the message's turn holds the conversation, so Stop reaches the message
  while the choice waits. A chosen model, and the model of an API request
  that waits in the queue, is held to the catalogue key it named: when that
  model leaves and another answers to the key as an alias, the message is
  refused rather than sent to the other model. An API request's model name
  is resolved to its key once, when it is submitted.
- A conversation created without an effort no longer keeps its model's
  default effort as its own, so a replacement model serves at its own
  default.
- A first turn's model becomes the conversation's in the same write as the
  turn's context record; a write that fails leaves neither and no longer
  marks a refused or incomplete turn as failed.
- A turn stopped by switching its conversation to Read-only while it was
  being admitted is recorded as stopped, not failed.
- A conversation whose creation fails after it was stored is removed, so a
  retried request makes one conversation.
- A delegated agent or workflow call whose scope switches off every model
  is refused instead of being sent to the installation's model.
- A turn that composes its context with a named JavaScript assembly no
  longer risks aborting the gateway with `Check failed: IsOnCentralStack()`.
  The script runs on a thread of its own, so the JavaScript engine has its
  whole stack however deep in a turn the assembly is reached.
- A detached delegation's result reaches its parent's conversation as soon
  as the parent can be told, instead of waiting for the conversation's next
  turn. One that ends while the parent is working, a delegated child
  included, is attached to the parent's reply as a delegation notice when
  that turn ends; one whose result arrives later, after further replies,
  is delivered at once and attached to the first reply that went out after
  the child ended. A reply could give only the child's state at launch,
  so a finished child stood as pending with nothing to correct it.
- A tool call cut short by a Stop says in the conversation what it had
  already done, live and after reload, and later turns are told the same.
  This holds for a call a plugin or a Python program makes, whose card and
  its caller's both say what it had done.
  A browser action that a Stop cuts short names what it acted on and where
  the page then stood, such as a click that had already reached a new
  page. A finished browser action's result names the element it acted on,
  which its arguments give only as a snapshot reference. A cancelled or
  interrupted call's card no longer says that later turns receive its full
  result.
- A workflow run's Stop always ends the run. A Stop that arrives while the
  run is parking ends it rather than leaving it parked to wake later; one
  that arrives after the script returned, while its workers finish, is
  accepted and halts them; and an interrupted run can be stopped before it
  resumes. A parent's Stop ends a composed child that is parked, and a
  parent now waits for a parked child instead of failing. A composed child
  whose parent has ended is never woken or resumed, even where stopping it
  could not be written.
- A workflow run's ending, its terminal account, its last budget reading
  and the audit event of what ended it are written together or not at all.
  An ending that fails to write is written again until it succeeds, keeping
  the result or error the script reached, and open views are told while it
  waits; the outcome is also recorded on its own, so a gateway that stops
  before the ending is written writes that same ending at its next start
  rather than running the script again. A Stop
  that reached a run after its script returned is recorded apart from a
  cancellation, so such a run keeps the result it returned. A composed child
  whose parent was stopped, during its drain or before, is ended rather
  than resumed even before the parent's own ending is written, a parked child is ended once its parent
  ends whether or not its wake is due, and a child stopped by its parent
  names the parent in its account even where recording the Stop failed.
- A workflow run whose caller goes away while it is starting, or while it
  is being cancelled, still starts or is still cancelled in full. A launch
  that fails before its engine starts ends the run as failed rather than
  leaving it running; a resume that fails that way returns the run to
  interrupted for the next attempt, without writing an account for it, and
  keeps trying that return while it fails to write.
- A workflow script that failed on its own keeps its failure when the
  gateway begins stopping at that moment, rather than being run again at
  the next start.
- Work a workflow run's script left behind — a composed child, a gate's
  evaluation, a wait on an event or a decision — finishes before the run's
  ending is written, so it can no longer discard that ending.
- A workflow that throws after a budget snapshot began its wind-down is
  recorded as wound down, as one whose wind-down a refused call began is.
- A read of a provider's listing no longer rewrites `config.toml`: a
  comment, or an edit made by hand and not yet restarted into, is kept.
  A save that changes nothing the file holds leaves it as it is.
- A changed listing no longer resets speech output that was checked, so
  speech is still offered after an hourly listing read.
- Switching off a model that `context.diagnosis_reader_model` or
  `context.diagnosis_synthesis_model` names is refused in words that name
  the setting, rather than saying the model does not exist.
- The count of a provider's listed models in Settings follows the rows on
  the page, so a model an hourly read adds is counted with its row.
- A model row in `config.toml` that sets `short_replies = true` on a
  provider other than an OpenAI Responses one is refused when the
  configuration loads, since no other provider's requests carry a reply
  length. A key Swage does not know in a model's row or its capabilities,
  such as a misspelt `offerred`, is refused too, rather than dropped with
  the setting it meant left unset.
- A model whose only effort control is a reasoning switch is no longer
  counted as serving a named level. Settings offers its default effort as
  Off or On, `model_list` and `model_provider` mark it with
  `effort_switches_reasoning: true`, a workflow call's attempt on it
  records no level, and a call's `minEffort` above `off` is refused with
  the reason, since switched on it reasons at its own depth.
- `model_provider` lists a model's default effort as a turn starting on it
  is served it: a level the model lacks as its clamp, and null beside its
  source where no request carries it.
- A delegated turn whose model sets no output limit in a generation preset
  sends the model's own limit, else its listing's, as an ordinary turn
  does, and records it in its snapshot.
- An entry its provider's listing marks as a model that answers no chat,
  such as an embedding or speech-recognition model, is no longer offered
  in the composer or as a default on the listing's word alone. A listing
  that says a model reasons without naming levels (Chutes, Phala,
  OpenRouter) gives it a reasoning switch, one that says its reasoning
  is mandatory gives no request a way to switch it off, and a llama-swap listing's
  `reasoning: false` makes `swage.model()` answer that the model takes no
  supplied reasoning unless its own row says otherwise.
- A conversation's later turns send what its earlier turns sent unchanged
  ahead of what they add, so a provider's prompt cache is read from one
  turn to the next, except where a message the later turn adds is joined
  to the last message the earlier request sent (see below), which then
  differs. The time to the second no longer opens the request each turn:
  each message a turn was sent carries the time the turn began, so the
  date survives compaction and trimming, and a workflow call retried on
  its fallback model sends its own time, as do the rounds it ran when it
  was stopped before answering. A brief the platform sends as a turn's
  input, such as the memory curator's, keeps its turn's time; a platform
  notice, such as the one a vetoed message leaves, carries none.
- A conversation carried on by another model sends a transcript that
  model's provider accepts. A tool call's id another provider would refuse
  is sent in a form it takes; a tool result reaches Anthropic and Gemini as
  a tool result rather than in a role they refuse or as plain text; a
  message left empty once another provider's reasoning is taken out is
  left out; and user or assistant messages side by side — a person's
  messages queued into one turn, a notice or delivered result after a
  person's message, an interrupted tool round's text before the next
  reply — go as one message to Anthropic, Gemini and Chat Completions
  servers. On Chat Completions, text joined to text stays one string,
  the two a blank line apart. An image attached by web address on another
  provider's turn reaches Gemini as a note that it was attached.
- A `<think>…</think>` block at the start of a reply from a server on the
  `openai` or `openrouter` protocol is shown
  and kept as its reasoning, and no longer sent on as what it said, unless
  the server gave the reply's reasoning in a field of its own before any of
  the block had gone out as reasoning. Where a turn sends its model's
  reasoning back on every request, the block goes back at the head of its
  reply, as the server sent it, to the same model on the same provider, and
  to no other; a reply's first line keeps its indent. A reply stopped
  while the opening of its text was still being read keeps that text,
  where it was left out.
- A summary of earlier tool rounds is written by a model that has read the
  person's request those rounds answer. The summariser is told which of the
  messages it reads stays after the summary, and is no longer told that a
  message it replaces stays; a later cut keeps that message where it has
  room for it beside the turn's own request, and the turn's own request
  where it has not. A message that spells the summary request's tags marks
  nothing. A cut never leaves the system messages alone, and a
  conversation whose every user message is delivered material still opens
  on one. A
  delegated agent's result, a platform notice, background handed to a
  delegated agent and the platform's own requests within a turn are never
  kept or marked in place of the person's request.
- On a busy machine, a plugin's hook or added step is no longer cancelled
  by the stop of the entry the same plugin ran before it. Such a hook's
  rewrite was skipped, or a tool call was refused with "the plugin's
  isolate was terminated: the program was cancelled", though nothing had
  stopped it.
- A tool result's image reaches the model in more of the places it should.
  An image upload is judged by the model the conversation's next turn would
  use, as Settings now has it, rather than by the provider configured when
  the gateway started. Images a delegated agent's tools saved are shown
  again when a person carries on that agent's conversation. A relative
  `SWAGE_HOME` no longer makes saved images vanish from requests. An image
  a plugin's step after a tool call adds to the result is saved and shown
  as one the tool returned is. A delegation's stored message no longer
  holds the bytes of images the delegated agent never sees. The process
  plugin schema publishes the `images` entries a tool result may carry.
- A token threshold for compaction counts tool calls and their results
  where the provider gives no token count, so a conversation made mostly of
  tool output is compacted on a local OpenAI-compatible model as it is on
  one that counts tokens.
- A plugin hook that fails — its handler throws, cannot be reached, is
  terminated at a limit or is stopped with its turn — is in the audit trail
  as `plugin_hook_failed` with why, where only a terminated one was recorded.
  A hook at a shared-function position is recorded as admitted only once its
  handler has run; one stopped before its handler started, while it waited
  for the plugin to finish another call included, or whose plugin failed to
  reload, is recorded as skipped, with why. The hooks at `turn_end` are told
  of a turn the person stopped, one an inbound hook vetoed (each refused
  message of a queued batch included), and one that ended early, as they
  are of one that ran to its end, a delegated child's included; a memory
  curation pass's turn is told once the steps around the curator have
  settled it.

- Plugin installs use saved revision history to choose the next number and
  preserve existing packages if an install fails. Settings → Plugins and
  `GET /api/plugins` show plugins with no active revision, including their
  saved history.

- Every GPT model from GPT-5 on, other than the chat-tuned ones, is asked for short replies on OpenAI's own Responses endpoint, dated snapshots and newer models included, where only four named models were. A model's `short_replies` capability sets it either way.
- On a machine with no certificate store, `swage run` reaches a plain-HTTP gateway, and model discovery in Settings and a plugin provider's model listing reach a plain-HTTP address, as they do elsewhere; an HTTPS address fails with the cause in words where discovery used to panic and `swage run` said only "builder error". A turn to a plain-HTTP provider works on such a machine too.
- Failed workflow workers count their reported tokens against the run's
  budget, including when worktree completion fails. Workers that fail
  before calling a provider leave the budget complete.
- Stopping a turn while a workflow that serves one of its steps is
  starting leaves no run behind, and a Stop that arrives after that run is
  recorded, before its script starts, cancels it. A run an agent starts
  with `workflow_run` is not stopped with its turn.
- `workflow_save` explains when the script header supplies the name or
  description, which metadata an update keeps, and how to save a copy.
- `budget.spent()` includes settled usage on every provider route, and `budget.remaining()` reads the fallback allowance alone, as `budgetSnapshot()` does, rather than adding route allowances into one figure.
- Wind-down journal entries identify the ledger whose working allowance ran out.
- `run_event_post` accepts only runs in the calling session's topic.
- Schedule gates read up to five open workflow runs, five unseen workflow
  endings and five pending events per open run.
- A turn that ended without a reply can be opened in the turn inspector from its last message, so a turn that failed before the model answered can still be looked into.
- A turn that fails before its agent runs — refused at admission because a configuration file cannot be read, or stopped by a draw, delivery or assembly failure — keeps the message it was asked and the cause it was shown, so the conversation reads the same after a reload and `GET /api/turns/{id}` carries the cause in `failure_message`. A memory curation pass whose topic configuration cannot be read fails its turn instead of leaving it pending, so the next pass runs once the file is mended.
- A branch taken from a failed reply says why the turn failed, as the conversation it was taken from does.
- A branch shows each copied turn's ending with its calls settled from the moment it is listed, and a branch of that branch shows the same endings. A branch taken while a turn is still recording why it ended copies that turn as unfinished rather than as an ending with no cause. A turn the gateway was running when it stopped says so in the conversation once the gateway starts again. A reply cut off by Stop while a tool ran is saved before the turn is recorded as stopped.
- Where two calls of a turn share a call id, each call's sub-calls are shown under it once its reply is recorded and go back to the model with it on the next turn, `tool_result_read` reads each call's own full result and outcome by the reference its replay gives, in the conversation and in its branches, and a call a hook blocked or a person denied is shown as a call of its own while the turn runs, not as the outcome of the earlier call.
- A message sent while another turn is running is admitted as a message sent directly is when its turn comes: its attachments are checked against the provider, the inbound hooks see it, and their rewrite is what the model reads and the conversation keeps. One that is refused stays in the conversation without reaching the model or memory, keeping only its text; one an inbound hook vetoes is not kept, as the refusal notice says.
- A message whose turn ended before any reply takes its recorded turn, text and cause in the open conversation at once — a slash command or an inbound rewrite included — so its turn record opens without a reload.
- The turn context inspector shows what a turn actually ran: the model selected apart from the attempt that served it, the endpoint each request went to (the URL requested, without any credentials in its base URL), a request prepared before its round labelled as not yet sent, the tool permissions and workspace root the turn ran with, an element's tool calls and results in its full text, and each succession summary's request and reply; a running turn's record refreshes until the turn ends. A summary the provider refuses or filters fails the succession pass as a cut one does, with the reason recorded, instead of standing in for the older history. An attempt whose settlement cannot be redacted keeps the request recorded when it left.
- Session previews in the recent list, sidebar, conversation selector, delete controls and Operator deck show plain text without Markdown formatting or link destinations. Operator session summaries are limited to three lines.
- The workflow-authoring skill states event-kind names as the gateway accepts them: segments are joined by `.`, `:` or `/` only, with `_` and `-` allowed inside a segment but never separating one.
- Denying a tool approval identifies the user's denial in the tool card and the feedback sent to the model, distinct from an approval timeout.
- The session archive-delay field states its one-day minimum and visibly refuses smaller values without changing the saved delay.
- Queued messages and the turn they start reach every open view in order; a queued message no longer overtakes the reply before it.
- A turn for a selected model goes only to that model's configured provider, with its saved URL and protocol: when that provider is unreachable, fails, or answers with something other than model output (an HTML page, another protocol's stream), the turn fails with an error naming that provider and its endpoint instead of being answered by another configured model. This holds when two models share an upstream model id on different providers, when a topic or agent overrides the provider entry’s URL or protocol, and when the selected model is absent from the gateway’s startup configuration.
- Provider streams that stop at an output limit or content filter before producing text retain that finish cause instead of reporting an endpoint with no model output.
- Provider refusals keep a visible account in the conversation with a way to retry or amend the request, instead of an empty reply. Exhausted empty provider responses retain their own failure account.
- Updating a schedule’s agent is refused with guidance to create a new schedule with that agent, rather than reporting success with the existing agent.
- Tool bundles appear in a stable order in Settings.
- After an approval decision, the model is told plainly whether the person approved or denied the tool call: a denied call reads as the user's final denial (it did not run and nothing is pending), and an approved call's result names the approval scope, once or for the session. Successful calls confirm they ran; calls refused by parameter validation say they were approved but did not run. Approval feedback leaves the tool payload, stored output metadata and hook input unchanged.
- Automation explains that Create schedule saves and activates a schedule without a gateway restart; the Autosave indication accompanies only the settings that save automatically.
- With no devices attached, the Operator Deck's Devices card says so and explains how to pair one with a one-time pairing code, matching the Approvals and Schedules cards' empty states.
- Tables in surface document modules show padded, bordered cells, so adjacent names, figures and statuses read as separate columns instead of running together.
- Assistant replies span the conversation column at wide windows, as tool blocks do: tables and code blocks use the available width, a table wider than the column scrolls inside itself instead of wrapping words mid-word, and prose keeps a readable line length.
- A workflow that fails on a named error keeps that error's name in the run record, so an unknown `agent()` option is recorded as `UnknownAgentOptionError` naming the option, and a missing agent as `AgentRequiredError`, instead of a plain `Error`.
- A scheduled run interrupted by a gateway stop records that nothing was delivered, with the interruption reason in its delivery account.
- With nothing awaiting approval, Operator shows Approvals as a slim full-width strip and gives Schedules the whole row, so schedule briefs and expanded run histories are no longer squeezed beside an empty half-width pane. A pending approval brings the side-by-side panel back.
- The sandbox starts when the runtime directory lies under `/tmp` or is too long for a Unix socket path, instead of timing out because the agent could not see its IPC socket. A sandbox that exits during setup fails at once, and the failure quotes the sandbox's own error rather than waiting out the timeout.
- A turn waiting on an approval shows its Allow and Deny card pinned at the foot of the conversation, in view however long the conversation is, and no empty generating reply stands in for it while the decision is pending.
- On the front page, schedule and run groups collapse and expand: a schedule group starts collapsed under a short label taken from the first line of its brief (the full brief shows on hover), with its run count and the latest run's state (running, interrupted, or when it last ended). Clicking the heading or the summary shows or hides its runs, and each group's choice is remembered between visits.
- Turn usage logs and subscribed completion events distinguish unreported token counts from zero and explain unavailable cost. Workflow Spend says when usage was not reported and distinguishes workers still running, failed, cut short, finished and unsettled.
- `swage --help` describes the product and its commands without internal caller instructions or daemon details.
- The front page's **New session** control sits at the top, above the recent sessions, and stays in place as the list grows; keyboard focus reaches it before the list.
- Editing a provider’s base URL validates it as adding one does, with an inline error for invalid endpoints.

- Passed one-shot cards in Automation and Operator show their latest run’s outcome, including failure and running work, and offer “Run again” to fire another run.

- Concurrent decisions on an approval release its operation once; a losing decision no longer expires the request or interrupts its turn.
- Answering a native file-tool approval with Allow runs the pending operation, including paths relative to a sibling folder; timed-out calls report an expired result.
- Invalid Tool bundles JSON clears the saved status and shows an error beside the field, while preserving the last valid saved configuration.
- The environment-credential warning appears once per provider at startup and once per configuration change.
- File search, read and edit recognise a binary file from its first 8 KiB and read no further, and file search reads text line by line. A search reaching multi-gigabyte model weights no longer holds each file whole in memory, which had grown the gateway past 20 GB.
- Provider rejections that cannot succeed on retry, such as an unknown model or failed authentication, end the turn immediately without a retry countdown.

- Underscores in fill-in blanks, such as `__:__`, render literally in assistant messages while ordinary underscore emphasis still renders as emphasis.
- PEM private keys are redacted whole, including their body and footer; truncated keys are redacted through the end of the input, and overlapping secret matches leave no plaintext tail.
- Retry badges name the model requested for the current turn.
- Stopping a turn ends a shell command running inside the sandbox, in both bubblewrap and fallback modes, and its call settles as cancelled.
- Failed shell commands and workflow runs show as failed on their tool rows, live and after reload.
- Paused schedules hide their inactive next-run time in Automation and Operator.
- A workflow call whose pinned model is unknown sends its own prompt to the declared fallback.
- Replies cut short by the output token limit retain their partial text and show an incomplete status with the cause in the conversation, delegated child record and parent completion notice.
- `gateway status` after a clean stop reports not running without an error and exits successfully; `gateway start` recovers after a hard kill even while the terminated process awaits reaping.
- A turn that failed, was interrupted or was cancelled keeps its explanation and its tool calls in the conversation after a reload, attached to the request it answered; a failed turn offers Retry.
- Native file tools refuse to write into a workspace attached without permission to change files.
- Experimentation variants serve a whole conversation; configuration changes apply when a new session first draws.

- Tool output written into an attached workspace no longer appears as untracked files in that workspace’s Git repository.
- Session previews in conversation, topic and operator lists show the latest user or assistant message; tool and system messages do not replace the preview.
- A turn interrupted mid-tool resumes without repeating tools that had already completed: each tool call is recorded as soon as the model selects it and settled when it finishes, a call cut off by a restart is settled as interrupted and one stopped with its turn is settled as cancelled, and the resumed conversation replays those calls with their results.
- Shared memory notes now save to the session's topic, or to general memory when no topic is selected, so later sessions in that scope can read them.
- Stopping a turn stops the shell command and its child processes when it runs on a device or directly on the gateway without sandboxing.
- Relinking a moved workspace keeps its label, permissions, trust and working-folder selection; a failed relink leaves the attachment unchanged.
- Surfaces opened by a topic when a person starts a session now appear in the local audit trail with their library origin and module content, and notify open surface views. Saving a surface to the library records the entry and its audit event together.
- Fresh schedule runs no longer open a topic's person-facing default surfaces; those defaults open when a person starts a session.
- Deleting a topic leaves library entries saved from it and other topics' default designations intact; the catalogue identifies the deleted origin, and seeded surfaces retain the source entry's name after its removal.
- Starting a session and moving to another scope before the gateway answers no longer activates the late session where the user now stands; it exists in the scope it was asked for and the recent list finds it.
- The top bar and the two-column surfaces wrap and stack on phone-sized viewports instead of clipping at the right edge, so every control stays reachable.
- A topic's default working folder and an explicitly selected workspace now pass the same trust gate as every other attachment: an untrusted selection grants no file access, and revoking trust removes the access it granted while leaving its configured permissions in place.
- `gateway restart` now tells a restart that failed after stopping the gateway apart from one refused before it, so the caller knows whether a running gateway was lost.
- The event-posting tool now names the event kind and payload shape an assembly decision accepts, including each finding disposition's fields and values; its previous example led a lead to post an answer the hold ignored.
- The shipped assembly pipelines' holds now post and await namespaced event kinds (`decision.needed`, `decision.answer`); the engine rejected the previous bare kinds, so no hold could be raised or answered.
- Anthropic-shaped provider streams now reject malformed tool-use blocks without a name before they can enter replay.
- Ending a workflow now closes its unanswered decision holds, stopping their watchers and removing them from the answer queue whether the run completes, fails, or is cancelled; late answers are rejected without adding decision history.
- Answering a workflow's decision and cancelling the run it waits on now settle against each other: exactly one of them takes effect, the loser reports the state the winner left and starts nothing, an accepted answer and the parked run's readiness to act on it are recorded together so a crash between them cannot strand the verdict, and a cancelled run launches no engine afterwards.
- A stale cancellation that loses to a resumed workflow run now withdraws only its own worktree-retention claim, so the winning run's recoverable work remains available.

- The composer keeps the text of a clipboard paste that also carries an image. Choosing several files attaches the usable ones and names each file it could not attach.
- Queued messages move into the transcript once, on the thread where they were sent. A view joining a queued turn sees its reply on that thread, and a queued API request runs on the model it named.
- Short reference materials keep their own Markdown code fences and trailing whitespace when quoted in the agent's context.
- A shortened tool result replayed after the account of its approval says it is shortened and how to read the rest, as any other shortened result does. `tool_result_read` reads a result too long for one reply in parts, each part's `follow_up` giving the `offset_bytes` of the next, so the whole of it can be read.
- A value registered as a secret is masked as `[REDACTED_SECRET]` in every table of the gateway's store except the secret store itself, in what the conversation socket carries, and in every JSON answer of the API except the secret store's, the recovery bundle's and the settings', however it came in: a person's message, a tool's arguments and result, a reply, an approval, a schedule, a topic, a setting's audit entry, a workflow's record. A record that is JSON stays JSON: its strings and keys are masked, a number or part holding a registered value becomes the marker string, and a record holding one across its own syntax becomes the marker string whole. A field named like an identifier or a slug (`id`, `session_id`, `slug`) in what a tool, a model or a person wrote is masked like any other; the store's own identifier and slug columns are never rewritten, and an answer keeps such a field only when its value is one of those stored keys, so a topic named with a registered word keeps the slug its links use. Streamed reply text is held back while it could be the start of a registered value, so a value split across tokens is masked whole. A tool's result is masked before the model reads it. Registering, rotating, revoking or restoring a secret changes what is masked at once.
- A sandboxed shell can read an active shipped skill's files and run its scripts, as `file_read` already could: the shipped skills' directory beneath the gateway's data root is readable and runnable from the sandbox, and never writable.
- Unsandboxed Python workers use the calling turn’s recording proxy for HTTP requests.
- Turns with both sandbox settings disabled can run without `HOME`, including when Python is disabled.
- Sandboxed Python workers can use runtime libraries beneath masked directories or `/tmp`, with the runtime mounted read-only.
- Sandboxed agents and Python workers can launch executables stored under `/tmp` while keeping other host temporary files private.
- `shell` no longer drops a command's standard error from its result when standard output fills the output limit. The two streams share the limit, so a short error after a long build log is reported whole, and each stream that is cut is flagged (`stdout_truncated`, `stderr_truncated`) with the path of the file holding all of it.
- A conversation summary is no longer requested under an output limit smaller than the length it is asked for. The hand-over notes of a long session, the agent runtime's summary of older messages, the summary passed to a delegated agent, the structured record and the choice of messages to drop each set no output limit of their own, so a reply is not cut mid-sentence, or inside its JSON, and then used as though it were whole. A summary the model itself reports as cut at its output limit is treated as a failed summary: the conversation falls back as it does when the summariser fails, and a delegated agent is told it has no summary. A delegation's `summary_budget` is stated to the summariser as a length to keep to.
- The agent runtime's summary of older messages is written from a transcript that says who each message is from and includes tool calls and their results, so a rule the user set is not mistaken for a remark of the assistant's.
- A plugin whose tool takes a built-in tool's name is left out at startup with a warning; before, it could be registered in the built-in's place on a host that did not register that built-in, and in `python_execute`'s place on any host.
- `workflow_run`'s description and the workflow-authoring skill give the started run's `id` and `state` where the result carries them, and say that a decision hold is answered by an agent holding `workflow_hold`: the run page shows a hold and takes no answer.
- A workflow carried by a topic's or a person's own skill no longer shares its id with a shipped workflow of the same skill and workflow name, so a run of it never resolves the shipped workflow's grants, whichever skill the resolving scope discovers.
- `tool_result_read` masks registered secret values in the stored result it returns, as the conversation's history does, instead of reading them back whole.
- An error that ends no turn — a message that could not be queued, a skill or approval request the gateway could not carry out — no longer marks the running request failed, and a gateway shutdown shows an unanswered request as interrupted, as the record says.
- Python execution has the standard Python built-ins. Idle workers stop without starting replacements until the tool is used again, and cancelled execution or gateway shutdown also stops the worker's sandbox.
- The project-docs skill no longer hands agent-guidance changes to a skill Swage does not ship: it reports proposed changes to `AGENTS.md`, and edits that file only when the request covers it.
- The orientation gives a registered secret's reference as `secret://<backend>/<id>`, the form the gateway resolves, where it gave `secret://<id>`, which was refused.
- The workflow tools no longer tell the agent to activate the workflow-authoring skill, which only the person can do: they name the skill as the catalogue lists it and the hosted `workflow-engine` document.
- `memory_write`'s description no longer repeats the curator's rules, which were untrue of a fact given in Settings.
- The orientation's workspace lines no longer call each folder "trusted": only a trusted folder is ever listed, so the word told a session nothing.
- The memory curator's own session is no longer told that it cannot write memory: a session offered `memory_write` is told it keeps memory.
- Failed settings saves leave configuration, managed credentials and the active runtime unchanged. History distinguishes absent values from strings and identifies its audit-event and saved-context sources.
- `file_edit` refuses an ambiguous passage whose occurrences overlap, rather than replacing one of them.
- Shortened tool results tell later turns that the earlier result was delivered whole and identify a retrieval route when one is available.
- Results recovered with tool_result_read remain available in later conversation history, and tool-call displays distinguish previews from full replays.
- Tool-call arguments can be inspected as readable values, including the text changed by file_edit.
- Fenced code in assistant replies stays readable and preserves its original text when conversations are reopened, without literal highlighting markup or repeated escaping.
- Plain-text assistant replies keep an 80-character prose measure while streaming and after completion.
- Session previews show readable HTML text instead of raw tags.
- Conversation and surface markdown tables share consistent styling with visible cell boundaries.
- Failed webhooks and automated turns without a reply now report delivery or runtime failures instead of validation errors. Schedule delivery messages name the failed target without repeating the reason; retry behaviour is unchanged.
- A chat turn interrupted while it waits for a delegated agent, or while recording that agent's result, resumes after a gateway restart instead of losing its reply or stopping the gateway from starting. The resumed reply stays in its originating chat and survives further restarts when batched with a scheduled brief, and later tool results no longer clear the pending delegation. A reconstructed child result still passes the gateway's message-send hooks; if one refuses it, the parent resumes with a notice of the child's fate that carries neither the refused output nor the hook's reason, which stays in the gateway log.
- Memory notice links open their page even when a curator instruction finishes while the page is loading.
- Links to app pages in conversation messages navigate within the app instead of reloading it.
- Topic workspace lists no longer show an empty-folder message while an attached folder is still loading.
- Retry in topic settings reloads an unavailable surface library.
- Tool-result displays keep all of a JSON file's content when it contains an `output` key.
- Conversation failure notices name the model and provider of the turn that failed, including a turn queued behind a running response, keep identifiers' case, put diagnostics behind a disclosure, and offer Retry and a link to provider settings.
- Opening provider settings directly keeps the app's navigation, and unsaved provider edits stay protected after switching settings tabs.
- A newly stored provider key is labelled correctly, and can be rotated, without reloading Settings.
- Speech synthesis is advertised only after a successful speech request, and a failed request makes it unavailable with a reason. Voice Settings offers a speech-model check and a retry after correcting the model or provider.
- New topic sessions select the topic’s configured default model, including API requests without a model; topic settings show the effective default and fresh composers preselect it.
- A topic whose configuration cannot be read still appears in the topic list, and its composer offers no model, instead of the whole list failing and the web UI failing to load.
- Topic settings distinguish loading from an empty workspace list and offer a retry after any topic-settings load failure.
- Long topic names use a compact heading so workspace controls stay in view.
- Tool results display readable output, including JSON embedded in quoted text, with raw envelopes behind a disclosure.
- Tool-call headers show file-edit paths and workflow names, with readable object and array fallbacks.
- Degradation-triggered succession carries established results, completed tool outcomes and current work alongside its diagnosis, including when the diagnosis is reused on later turns.
- Runtime fallback compaction keeps tool calls with their results across summarisation and both truncation tiers, preventing orphaned results in later model requests.
- Anthropic messages completions accept thinking blocks alongside text, so conversation summaries and degradation diagnosis calls can decode the proxy’s responses.

- The published settings schemas require a delegation depth of at least one, matching settings validation.
- Delegated sessions keep their chain depth and creation-time limit on later turns and named continuations; changed limits apply to fresh chains.
- External agent messages refuse delegation beyond the sender’s chain limit before creating a child, and record the depth reason.
- Automation reports invalid delegation depths without saving or replacing the entered value.
- Externally started delegates honour their actual depth and the initiating agent's delegation limit.
- Delegated children resolve default effort through their selected provider and retain that value for continuations.
- A failed task-prompt selection audit insert allows the delegated child to run with the definition's default prompt.
- Named child continuations retain their creation-time model, effort and prompt selection, even after forced pins change. Child selection records belong to actual child turns.

- Memory page reads and notice links keep the latest selection when responses arrive out of order, including reads overtaken by a curator edit.
- Successful memory curation keeps its reply and updated page when the following listing refresh fails; the refresh error names its scope.
- A general memory page open in Settings updates when an instruction sent to a topic changes it.
- Memory listings remain visible when another scope fails to load, with failures shown beside the affected scope.
- Opening a memory page selects that page's scope for curator instructions, including pages opened from notices.

- Topic tags, library tags and the library catalogue's tag filter follow one rule: tags are trimmed, lower-cased and kept once, so a tag saved in any spelling matches a filter in any other. Annotation tags keep their case.

- Workflow run pages refresh until completion and show parked waits, shared placements, provenance links, attempt options, liveness and returned source outcomes.
- Session agent names come from the session’s own topic, including when topic definitions cannot load; missing definitions display “Unavailable agent”.

- Open conversations show their recorded agent definition, including after reopening or reloading, rather than the agent selected for a new conversation.
- Workflow worker conversations identify their agent as a workflow worker rather than Swage default.
- Sessions can read shipped skills and their carried guidance without location approval, including after a gateway restart; other locations still require approval.

- Queued scheduled turns acknowledge workflow endings only after successful settlement; failed turns leave them available.
- Schedule gates retain workflow runs that complete while their digest is being read.
- Workflow status and open accounts include active workers' start and first-output times.
- Open workflow overviews omit worker prompts, results and provider-round bodies; named-run inspection retains the full journal.

- Schedule gates acknowledge workflow endings after a successful outcome is durable, keeping failed attempts visible to the next gate.
- Workflow and detached-child start observations capture their state and timestamp in the same storage read.
- Interrupted workflow cancellation is refused plainly, and unclaimed cancellation requests leave no misleading audit record.
- Workflow run status explains how to acknowledge handled run endings.
- Workflow and delegated-child starts report their observed state and time, including work that finishes immediately.
- Open workflow inspection includes the provider-round activity shown on the run page.
- Workflow author errors retain their classification and identifier case; empty partial results are omitted and engine traces are secondary.
- API workflow cancellations retain their source and request time in the terminal account.
- Workflow endings close outstanding holds consistently; late answers report the settled run state.
- Leads and schedule gates discover unseen workflow endings through bounded, durable acknowledgements.
- Configuration history retains changes between a missing value and the literal environment-variable name `unset`, while suppressing absent-to-null rows.

- Settings labels the provider credential input “API key”; history labels credential environment variables separately.

- Configuration history uses Settings’ labels, including provider credentials, and shows creations, deletions, unchanged saves, arrays and single-field changes without misleading or duplicate field rows. Null and absent values both read as unset.
- File search keeps scanning efficiently after the result window fills, preserving result bytes and total counts.

- Tool-output creation refuses planted directory and file links, preventing sandboxed commands from redirecting gateway writes outside output storage.

- File search runs off the async runtime, stops on cancellation or a deadline, confines symlinks to the approved root, and retains only the requested result window while counting matches. Case-insensitive matching preserves contextual Unicode lowercase, including Greek final sigma.
- File reads retain a bounded byte window; binary files whose metadata cannot give their size report an unknown length.
- File path checks preserve non-UTF-8 roots and accept canonical paths through approved symlink aliases. An untrusted child workspace cannot release a read-only parent's restriction, and device-owned paths outside gateway attachments are checked on the device.
- Replacing a non-empty file with `file_write` reports the prior byte count.
- Local gateway tool-output artefacts use managed session scratch storage, so read-only workspaces remain untouched and shell inspection returns its output. File tools can read only the artefact subtree through this grant and cannot modify artefacts.
- Give session surfaces bordered controls and edge spacing, wider modules, a surface list above creation, and direct module navigation.

- A workflow run's record shows every gateway interruption it lived through — a boot that found it running, or parked — and the run view lists them. Each attempt of a worker call records why it was dispatched: the first dispatch, a redispatch after an interruption (whose earlier attempt's outcome is unknown and whose tool calls may have been applied), or the declared fallback serving after the primary failed; the run detail words the two apart instead of calling every redispatch an interruption. The run's Done summary marks workers redispatched after an interruption and discloses that their effects may have been repeated.

- The turn inspector shows the final provider attempt’s full request for each round and keeps failed attempts’ requests beside their entries, including cross-protocol failover.

- Turn inspector instruction summaries count each configured file at its original hierarchy level, including topic instructions.

- The turn context report’s `provider_attempts` identify each attempt by `id`, `provider`, `model_id` and `route_id`, so separate providers’ first attempts are distinguishable. Each attempt records `started_at_ms` and `outcome`, plus `ended_at_ms` when it settles. The record includes the redacted `request` and `error` when available. Stopping a turn marks its active provider attempt as `interrupted`.
- Surface renames and note resolutions commit with their audit event; a failed audit write leaves the surface unchanged.

- Surface reads by the agent omit resolved notes while the HTTP response and stored record retain them.

- Retrying a surface rename or note resolution clears the previous failure notice.

- Failed checklist saves keep an open surface note and its unsaved text.

- Shared-session channel arrivals keep their order across chats, and queued branch replies stay on their own thread in the live conversation.

- Developer channel messages join the durable session queue during a turn. Telegram polling continues while the assistant answers; queued inputs retain their thread destinations, replies are delivered once per target, and deleting a session settles its waiting scheduled work. Delayed queue acknowledgements cannot restore drained messages.
- Telegram linking codes last 24 hours, survive application-state reconstruction, and remain readable through the channel onboarding API until successful single-use redemption. Invalid destinations leave their codes available.

- Supervised gateway restart bounds complete health probes by its readiness deadline while preserving service-manager ownership.
- Gateway start reports the daemon’s startup error promptly, and CLI help lists commands with one product summary.
- Saving an agent definition refuses `require_approval` in its tool-permission overlay instead of accepting an ignored approval requirement.
- The web UI serves Bebas Neue, Hanken Grotesk and DM Mono from bundled font files without contacting Google Fonts.
- LAN installation accepts a host and port, saves valid gateway defaults, and finds release artefacts under a custom Cargo target directory.
- Failed surface renames and note resolutions preserve unsaved module edits and note drafts.

- Library cards and topic-default choices distinguish same-name saves by time and origin.
- Agent catalogue results include save times; saving an existing name explains that it creates a separate entry.
- The save-to-library form has persistent visible labels, reviewable descriptions and tags, and explains what is preserved.
- Shape-only surface copies explain why their modules start empty.
- Surface tools resolve session surfaces by title and return useful surface listings for invalid references and unknown arguments.
- Rendered checklist boxes save their changes to Markdown with the same revision checks and conflict choice as a module edit.
- Whole-module replacements report when they discard most of the previous source.
- Browser navigation keeps working after settings or grant changes, retaining the logged-in profile; startup timeouts explain how to recover.

- Oversized browser snapshots retain the article’s opening paragraph through ignored accessibility wrappers and preceding infobox tables instead of eliding it.

- Workflow calls that name an unknown model now fail at that call instead of silently using the default model.
- Workflow call author errors now fail before a worker or child workflow starts, and propagate out of parallel and pipeline rather than being reported as a failed worker slot.
- New-conversation controls now create and navigate immediately.
- New-conversation agent pickers now show every available definition by name.
- Live replies now remain with their conversation while the user changes conversations or opens Operator.
- Workflow runs interrupted by a gateway restart now resume: startup recovery returns an orphaned worker thread from `processing` to `idle` so the recorded continuation can replay.
- Deleting a surface annotation now records its removed body and tags atomically, advances the surface timestamp, and rejects a concurrent second delete as not found.
- Open surfaces now refetch after their work-surface connection recovers, so updates missed while disconnected appear without a manual reload.
- Work-surface sockets now retain a surface update emitted while their WebSocket handshake is completing.
- One-shot self-wakes now retry after their active turn instead of being consumed as an overlap skip.
- Continued workflow workers now retain the skill selection made when they were created.
- Workflow terminal-budget audit entries now settle to failed after bounded completion-write retries, rather than remaining started.
- Carried workflows excluded for invalid metadata are now recorded in the local audit trail.
- Remote-device registration now refuses a Local target consistently, including pairing and recovery imports that have no local producer.
- Workflow-script updates now retain source-header descriptions, expose their whole delivery grant in configuration history, and return 404 for an absent script.
- Rejected tool approvals now render as failed calls in the conversation transcript.
- Immediate tool-approval rejections now settle reliably instead of timing out when they arrive as the prompt is shown.
- Gateway runtime discovery no longer reads a partially written metadata file during startup.
- Compaction audit records now count every source message replaced by a successful summary.
- Compaction preserves a native threshold breach when a later count is unavailable while retaining estimate fallback for providers without native counting.
- Context compaction now counts tokens with the selected completion model.
- Tool-schema guidance now describes every `allOf` branch as required together.
- Workflow metadata headers now accept valid unquoted keys that begin with `$`.
- Accepted sandbox-degradation approvals now resume attended turns so ordinary tool approval, execution, and assistant output can continue.
- Schema-constrained workflow agent calls now return `null` after exhausting validation attempts, while ordinary agent and turn failures still throw.
- Unattended turns now refuse a relative managed scratch root with an error naming how to configure a deliberate root, and record their resolved tool root in turn diagnostics.
- Terminal Chat Completions stream events now preserve reported token usage when it arrives alongside the finish reason.
- Gateway startup now reclaims worker worktrees and their Git registrations left behind by an unclean exit.
- Provider-facing tool schemas now retain stripped validation requirements in their descriptions, helping models form valid schedule delivery targets on the first call.
- Portable JavaScript workflow `meta` headers now seed saved script details, and the unused workflow-script `agent_id` query has been removed.
- Reserved workflow workers no longer load configuration, skills, named context elements, or JavaScript assemblies from an `__workflow_ephemeral__` agent directory, and that directory's skills are no longer listed by the skills API.
- Sandboxed dispatched-agent shell tools now mount the minimal device filesystem over the read-only root and add narrow per-node device rules to the Landlock ruleset, restoring standard device access for ordinary Git initialisation and commits.
- The conversation surface control no longer appears active while settings are open.
- Surface navigation now marks Settings, rather than a hidden conversation or operator surface, as active while it is open.
- Reconnecting after a dropped socket now clears only the captured live turn when its refreshed conversation is terminal.
- Gateway startup now directs legacy environment credentials to their governed secret-management routes.
- Missing file-like frontend paths now return HTTP 404 instead of a successful SPA shell.
- Turn-context inspection now shows exact built-in orientation and working-norm excerpts plus active skill names, while leaving operator and conversation content unpreviewed.
- Resumed workflow runs now park durably when a long timer follows an agent, child-workflow, or gate completion.
- The first rendered web frame now uses the light theme's complete token set before display preferences apply.
- Primary actions in topic operations and schedule automation now use an AA-compliant light-theme treatment.
- Tool-call and connection-error failure states now use the shared error treatment instead of action orange; connection loss and reconnection keep their ordinary connectivity treatment.
- Inline-turn and approval errors now use the error-token wash in both themes.
- Workflow scripts now reject unrecognised `agent()` and `agentStart()` option keys before dispatch instead of silently dropping them.
- Reloading the web UI now returns to the open topic instead of the topic picker.
- Operator schedules now show their complete execution target from every topic.
- The topic picker now describes only the topic behaviour the product provides.
- Session-scoped approval grants now apply only to the conversation session that granted them.
- Explicitly disabling the sandbox no longer also requires the degraded-execution opt-in.
- Gateways started with distinct explicit data roots now keep separate runtime metadata and report their own addresses.
- A data root this build will not open is refused with what to do, instead of a raw missing-workflow-table error.
- Chat Completions streams now deliver every parallel tool call accumulated before completion.
- Nullable object-valued tool parameters no longer fail nested required-field validation when set to null.
- Gateway start and restart failures now describe already-running and restart-refusal states truthfully.
- Bare skill commands now run as persisted conversation turns instead of leaving the composer waiting indefinitely after activation.
- Restarting a gateway now preserves its effective data root and runtime directory, and leaves the running gateway untouched when those values cannot be recovered.
- Workflow scripts now reject non-string `agent` and `agentStart` prompts before dispatch instead of silently sending coerced text such as `[object Object]` to workers.
- Starting a new conversation now returns the composer reasoning effort to **Model's default** instead of carrying over the previous conversation's choice.
- Channel delivery totals and latest-delivery times now include only responses that were actually sent.
- Conversations with unrecognised model selections no longer apply the configured default model's reasoning effort.
- Rejected malformed tool calls no longer replay into provider history and prevent the conversation from continuing.
- Configured workflow token ceilings no longer prevent permitted parallel agent calls from sharing the working allowance while preserving the closing reserve.
- Development-channel no-ops now appear as `not_sent` with an explanation instead of claiming successful delivery.
- A delayed not-found response for an earlier conversation no longer clears a conversation selected while that check was pending.
- Browser back and forward navigation now restores the active conversation route when loading the destination fails.
- Provider fallback catalogues are current, attendance audit records distinguish interactive turns, and the context inspector identifies per-element token counts as non-additive estimates.
- Retained built-in workflow IDs now return not found after a same-named authored workflow shadows them, while the authored workflow remains readable and launchable by its own ID.
- Sandbox startup no longer fails when `TMPDIR` has a long path.
- Sandbox startup now falls back from an overlong `XDG_RUNTIME_DIR` socket path and reports how to correct a path that cannot fit.
- Generated TypeScript turn-poll responses now expose token counts as numbers rather than bigints.
- Fresh-session schedules created from Settings now use the currently selected topic.
- Agent definition details now show the configured maximum output retries.
- Switching topics no longer carries an unavailable agent into a new conversation.
- A temporary agent-inventory failure at startup no longer hides the available gateway.
- Streamed tool calls now remain attached to their assistant turn after completion and appear before the response both immediately and after reloading conversation history.
- Conversation connections recover after a gateway restart, explain when another tab owns the conversation and how to retry, clear that warning once reconnected, distinguish that refusal from transport loss, keep a running turn when another tab refuses a reconnect, and ignore late events from sockets replaced during navigation.
- Missing or invalid conversations stop connection retries with an explanation and Retry, while gateway transport failures continue to reconnect.
- Messages sent while a conversation connection opens report a delivery failure if another tab refuses ownership, ending the local waiting turn.
- Deep-linked conversations stay connected when their scope’s session list fails to load.
- Switching session scope clears the sidebar immediately and ignores older list responses.
- General sessions show “General” in the header; named topics keep their topic label.
- Selecting another session prevents an outstanding creation response from changing the conversation or URL.
- Conversation navigation and creation failures show their own recoverable errors, including the gateway’s error code and message, while the current conversation remains available.
- The session-start topic selector and the recent-session topic filter can search large topic catalogues.
- Tool records and completion events report the call’s `outcome`, execution `stage` and `completion`. They distinguish operation failure, refusal, cancellation with unconfirmed completion, and validation after execution. Signal-terminated shell commands report failure. Approval feedback says whether execution began. Errors sent to the model say when an operation ran before its result was rejected or when it may have run, with the source detail and advice.
- Approval expiry under the interrupt policy records an unexecuted, expired tool call and names the timeout in live notices and replay; it is not reported as a person stopping the turn.
- Stop keeps calls and their turn cancelled in live views, conversation readback and subsequent context.
- Approval decisions keep their waiter after a failed settlement, honour accepted answers when timers are ready, and apply the configured expiry policy through both client routes.
- Failed turns keep their cause in polling, history and queued schedule records. Provider overload remains distinct from rate limiting.
- Empty browser scroll references and workflow name or source arguments are rejected before they are used.
- A diagnosis that reaches its output limit is recorded as incomplete, and the session uses threshold succession without carrying the truncated synthesis.
- A turn's context describes only the tools that turn is offered: memory guidance, the orientation's preferred tools and the surface tool descriptions no longer name tools or operations the session cannot use.
- Installation refuses binding flags without `--lan`, prints IPv6 addresses correctly, directs ephemeral-port users to status, keeps unspecified host, port and configuration defaults, and restarts only a gateway confirmed healthy and running.
- Settings → Channels issues link codes for the selected integration and topic, or unscoped in General, names that destination before issuance, and records issuance in the local audit trail without exposing the code.
- Channel link codes show instructions for their own integration; Telegram codes include the complete `/link` command.
- Inputs queued while a session is busy keep their arrival order, including inbox arrivals whose destination resolved later.
- Run pages show readable local times with exact timestamps available on hover, and completed provider rounds show their elapsed seconds.
- Worker cards show status, model, effort, placement and provider-round count before a collapsed, expandable briefing.
- Run pages require a recorded timer entry before showing a timer wake, label decision holds explicitly, and keep multiline script errors under Error details.
- Gateways bound to a LAN address stop gracefully with `swage gateway stop`; refused shutdown requests report their reason instead of calling the gateway unresponsive.
- Settings keeps its heading, section navigation and save feedback visible while its fields scroll.
- Settings save feedback is quiet and transient, and says that saved changes, including Sandbox, apply to new turns.
- Automation settings name every input for assistive technology, with visible labels for context, approval and permission fields and seconds stated for both timeouts.
- Settings refuses context assembly names absent from every known global, topic and agent hierarchy, naming the unknown assembly before saving.
- Long sessions no longer fail ordinary file and shell calls with "missing required field" after the model copies earlier tool calls from its history.
- Interrupted sandbox IPC reads retain partial frames, so the next call can complete the frame without corrupting the connection.
- Sandboxed shell commands honour `shell_timeout_secs` even after closing their output streams, report that limit when they time out, and leave later calls receiving their own replies.

- The conversation composer now reflects newly saved provider and model settings without requiring a surface reload.
- Fresh-session schedules can now use the calling conversation's topic without requiring its UUID.
- Workflow runs now retain their reserved token allowance for final closing work, even when earlier agent calls are still running.
- Failed workflow runs now retain a durable handover identifying the failed call and the events delivered or still pending.
- Provider responses that complete without usable text or tool output are now treated as failures, allowing retries or failover instead of silently producing an empty result.
- Workflow wake gates now honour configured models on non-default providers.
- Failed conversation turns no longer leave the conversation blocked from starting another turn.
- Completed assistant replies now retain their turn identity, so their assembled context can be opened immediately from the conversation.
- Tools requiring approval are now available only when explicitly allowed, while allowed tools still pause for human approval before execution.
- Turns with an unknown forced variant now fail with a clear configuration error before any model request is sent.
- Conversation and topic-session creation now rejects undeclared request fields instead of silently ignoring them, preventing accidental creation in the wrong topic.
- Delegated and dispatched workers now remain limited to the tools and approvals granted by every agent in their dispatch chain, including after nested delegation and after permissions change while a run is paused.
- Workflow runs now replay consistently across gateway restarts and parked waits, without resurrecting runs cancelled concurrently.
- Attaching a workspace to a topic, changing its trust or access, and
  detaching it write the attachment, any change to a topic's or a
  session's working folder, and the audit record together, or none of
  them: an attach that is refused no longer leaves the topic's working
  folder set, and changes made at the same time each record the state
  they replaced. A change already accepted when the gateway begins to
  stop is finished before the data root is released.
- A turn's failure reaches open views only once it is recorded, so what
  a view is told and what polling the turn answers agree.

## 0.0.5

### Breaking changes and upgrade notes

- **Upgrading from 0.0.2, 0.0.3 or 0.0.4:** a data root made by any of
  these releases opens under 0.0.5 and rebuilds its store into 0.0.5's
  schema before the gateway starts. Stores from 0.0.1 or from builds of
  `main` between releases are refused before anything under the data root
  is written.
- **Tool-result images in shared output directories:** tool-result images
  saved by delegated sessions in a shared output directory on 0.0.2, 0.0.3
  or a 0.0.4 release that uses shared output are replayed as text
  references. The files stay on disk; Swage cannot tell which session owns
  each file in the shared directory.
- **Provider-call wrappers that put a delivered secret in the body:** a
  provider-call wrapper that returns a body rewrite carrying a secret
  value delivered to that invocation is now refused and stops the call,
  where 0.0.3 masked the value in place. Review any placed wrapper that
  injects delivered secrets into request bodies rather than headers.
- **Conversation-socket clients:** `attached` is the first frame of every
  admitted socket; answer every `heartbeat` frame or be released after ten
  seconds; name channels in the upgrade query (a later `subscribe` takes
  effect at its `subscribed` acknowledgement and replays nothing); and
  `MessageView` carries `parts` in place of `tool_calls`.
- **Restarting a gateway from 0.0.2 or earlier:** such a gateway holds no
  data root for `swage gateway restart` to hand on. Stop it and start it
  again rather than restart it.
- **Addresses in the web interface:** the separate start page is gone and
  a new session is ready for its first message at `/`; the operator page
  is now Activity at `/activity`. `/settings/automation` and
  `/settings/display` still open the pages now called Tools and
  Appearance.

### Added

- **Settings → Accessibility:** kept in the browser: movement on, off or
  following the system's reduced-motion setting; the background pattern on
  or off; more contrast; underlined links; and text size and spacing. With
  movement off the page draws no animation frames.
- **Folded tool calls:** a reply's tool calls fold into one line that says
  what was done ("Ran 4 shell commands, read 2 files") and opens to the
  calls themselves. A call that went wrong is named on the folded line and
  stands open inside the group, and a surface or workflow run a call
  produced is drawn as a card beside the group, never inside the fold.
- **Schedules can be changed and deleted:** the Schedules page changes and
  deletes a schedule and shows each schedule's runs. Until now a schedule
  could only be made, paused and run from the interface.
- **Surface addresses and opening messages on the wire:** `surface_write`
  and `surface_library` with `add` return `view_url`, the app address of
  each surface they changed or created, as `workflow_run` already does.
  `RecentSession` carries `opening_message`, the first message the person
  sent, which the session list names an untitled session by.

### Changed

- **A rebuilt web interface:** navigation has four places: Sessions,
  Activity, Schedules and Settings. Sessions lists every session beside
  the open one, with a topic filter. Activity shows what is waiting on
  you, what is running and what ran last, and its Record view holds the
  audit trail: events, setting changes, variants chosen and turn context.
  Settings has one navigation list grouped as Models, Agents, Tools and
  safety, Connections and This browser; channels and devices each show
  their status beside their configuration, and the provider page lists
  providers first and opens one at a time. A topic's settings read About,
  Folders, Surfaces, Sessions and Security. The surface library is reached
  from a session's surfaces pane and at `/library`. A settings page says
  whether its changes are saved in a mark that stays in view while the
  page scrolls.
- **Dark and light themes:** both are drawn from one set of colour tokens
  (`frontend/src/lib/styles/tokens.css`), set in Geist and Geist Mono,
  with a hatched background that responds to the pointer and thins out
  towards text. All text sits on solid ground.
- **Replies drawn in arrival order:** the conversation view draws a
  running reply's passages and tool calls in the order they arrived, keeps
  that order when the reply settles or reloads where delivery order was
  recorded, replays a running turn from its start after a refresh or
  dropped connection, and replaces a silent socket after fifteen seconds.

### Fixed

- **The data root a gateway holds:** it is the directory a start opened,
  not whatever its path later names. `swage gateway start` resolves the
  links in the path once and holds that directory; `swage gateway restart`
  of a standalone gateway starts the next gateway on the directory the
  running one holds, and is refused, with the gateway left running, where
  no gateway holds the directory the path names.
- **Per-model settings for plugin provider adapters:** a plugin's provider
  adapter is given the settings saved for the model a round is for in both
  `request` and `reply`, where a settings section varies by model;
  `models` is still given the section defaults.
- **JavaScript assembly on a thread of its own:** a turn that composes its
  context with a named JavaScript assembly no longer risks aborting the
  gateway with `Check failed: IsOnCentralStack()`. The script runs on a
  thread of its own, so the JavaScript engine has its whole stack however
  deep in a turn the assembly is reached.

## 0.0.4

### Breaking changes and upgrade notes

- **Upgrading from 0.0.2 or 0.0.3:** a data root made by release 0.0.2 or
  0.0.3 (which shipped the same schema) opens under 0.0.4 and rebuilds its
  store into 0.0.4's schema before the gateway starts. The new store is
  built beside the release store, which is only read, and replaces its rows
  in one transaction with WAL rows preserved and a SHA-384 replacement
  guard. Stores from 0.0.1 or from builds of `main` between releases are
  refused untouched.
- **Ambiguous listing keys and scope defaults in `config.toml`:** check the
  following before upgrading from 0.0.3:
  - If an installation default (`models.default`), a topic or agent scope
    default, or a diagnosis model (`context.diagnosis_reader_model` /
    `diagnosis_synthesis_model`, including one named by hand through an
    alias equal to an ambiguous listing key) uses a listing key that two
    configured providers could generate, add a model row at that key naming
    its provider and model ID. Startup requires an unambiguous choice.
  - A topic or agent scope default whose configuration switches off every
    model it has is now refused, saying every model it could run on is
    switched off, rather than silently running on the install's provider.
- **Saved conversation model choices on upgrade:** a conversation's saved
  model alias is carried as the catalogue key it names in its own scope,
  read from the saved configuration; known withdrawn listing keys stay with
  their model, and workflow workers use the catalogue scope saved by their
  run. Conversations whose choice cannot be matched ask for an explicit
  choice before sending another turn. After upgrading from 0.0.3, a
  conversation model choice saved under a generated listing key owned by a
  configured row, or one made in a workflow worker's session written to
  directly, may need to be chosen again (and the latter may be carried to
  another model).
- **Stored digests upgraded to SHA-384:** upgrading from 0.0.2 or 0.0.3
  recomputes protecting digests with SHA-384 and records the carry in the
  audit trail. A tool-result replay (`sha384`) or workflow journal entry
  (`args_hash`) whose digested text can no longer be found in the store is
  left with no digest, so the replay's preview stands and a resumed run
  does not reuse the recorded result. A managed secret whose encryption key
  was not at hand at upgrade time (or belonged to another key) is marked
  unconfirmed and read with whichever key decrypts its ciphertext, so
  restoring the right key afterwards still reads it.
- **Protocol and API changes:** tool-result replay digests now use `sha384`
  in place of `sha256`. `GET /api/turns/{turn_id}` adds `serving_models`.
  `TopicResponse` (`GET /api/topics`) and the `topic` tool listing add live
  workspace attachments and security readings (or `security_error`,
  `workspaces_error`, and `path_error`), and `session_permission_preset`
  `switch` distinguishes `changed` from `unchanged` with `previous_preset`
  and `preset`.

### Added

- **Post-quantum outbound TLS:** every outbound TLS connection made by the
  gateway and CLI — provider calls, model listings, fetches, channels,
  deliveries, and CLI and device links to a gateway — offers post-quantum
  key exchange first (`X25519MLKEM768`, then the other ML-KEM groups),
  P-384 and P-521 next, then X25519 and P-256; requests ML-DSA signatures
  first and ECDSA on P-384 or P-521 next; verifies certificate chains
  signed with ML-DSA-44, -65, or -87; and prefers SHA-384 cipher suites
  over SHA-256. CLI and device WebSocket links use `rustls` against system
  roots, removing the build-time dependency on OpenSSL headers.
  - **Exceptions:** the desktop shell's own connection to a gateway is
    excepted because Electron makes it with Chromium's TLS stack, which
    Electron exposes no API to configure. External programs Swage runs keep
    their own TLS and sit outside Swage's TLS stack: the browser driven by
    the gateway's browser tools, `git`, the Codex app server, and any other
    command an agent runs or process a plugin runs.
- **Protecting digests on SHA-384:** every hash that guards integrity or
  key binding now uses SHA-384, with no protecting hash excepted:
  tool-result replay digests (`sha384`), managed-secret encryption key
  fingerprints, workflow journal request hashes (`args_hash`), the pinned
  V8 archive checksum (`sha384` in `v8-archive.toml`), and the store
  replacement guard.
  - **Identifiers and content addresses kept on SHA-256:** hashes that act
    only as identifiers or content addresses remain SHA-256: experiment
    variant draws, git SSH signing-key fingerprints (OpenSSH's own format),
    synthetic and portable tool call IDs, delegate worktree owner
    identities, workflow run source records, store schema fingerprints,
    audit payload and knowledge body content addresses, and build stamps.
- **Independent turn follow stream (`/api/turns/follow`):** clients and
  `swage run` can submit and follow a turn on its own WebSocket without
  holding the browser conversation view. `swage run` activates leading
  skill slash commands, applies the unattended approval policy, and reports
  incomplete replies.
- **Turn serving-model attribution:** `GET /api/turns/{turn_id}` reports
  `serving_models` (`model_id`, `provider`, and `provider_id`) from the
  turn's own record, including failed or interrupted attempts whose output
  reached the turn and Codex app-server reports.
- **Live topic configuration and preset switch outcomes:** `GET /api/topics`
  and the `topic` tool share one listing carrying attached workspaces and
  security settings as Settings shows them (scoped in the tool to what the
  caller can read without asking, with per-topic errors isolated).
  `session_permission_preset` `switch` reports `changed` or `unchanged`
  with both `previous_preset` and `preset`.
- **Turn-ending and interrupted-call audit reasons:** the audit trail
  records why each turn ended (shutdown, Stop, failure, provider refusal,
  content filter, output limit, approval timeout) and why unfinished tool
  calls were interrupted, including calls recovered on startup after a
  shutdown.

### Changed

- **Unavailable models refused before dispatch:** conversations and agent
  definitions referencing a model that left the catalogue or was switched
  off are refused before running; workflow calls inheriting an unavailable
  agent model fall back to their declared `fallbackModel`.
- **Per-route workflow budget accounting:** each attempt of a workflow
  worker call (including declared fallbacks and re-dispatches across
  provider routes) is charged against the route allowance that admitted it,
  keeping reported usage however the attempt ended.
- **Atomic workspace attachments:** attaching a workspace, changing its
  trust or access, and detaching it write the attachment, any working-folder
  change, and the audit record atomically, finishing accepted changes before
  gateway shutdown releases the data root.
- **Queued-turn Stop admission:** stopping a turn during inbound admission
  returns untouched inputs to the front of the durable queue.

### Fixed

- **Stopped tool-call accounts:** a tool call cut short by a Stop reports
  what it had already done in the conversation live, after reload, and in
  later turns' replay — covering direct calls as well as nested calls from
  Python, isolate plugins, and process plugins — with registered-secret
  masking and leak detection applied before persistence or emission. A
  stopped browser action names the element it acted on and the page reached
  (including if Stop arrives during `finish_audit`), a completed browser
  action's result opens with its resolved target, and cancelled or
  interrupted cards omit the "Later turns receive the full result" line.
- **Prompt detached-delegation delivery:** a detached delegation's result
  reaches its parent conversation as soon as the parent can be told —
  attached to the reply when the parent's turn ends, or delivered
  immediately and attached to the first reply after the child ended —
  instead of leaving a finished child shown as pending until a later turn.
- **Durable single-transaction workflow run endings and Stop handling:**
  workflow run endings, terminal accounts, last budget readings, and ending
  audit events write together; Stops arriving while parking or draining
  reliably end runs and composed children; and a failed script keeps its
  failure across gateway shutdown.
- **Browser audit and shared secret masking:** browser actions write
  consistent audit records and share registered-secret masking across
  encoded spellings.
- **Transcript dates, inline reasoning, and delegated output limits:**
  fixed edge cases in per-message turn timestamps, `<think>…</think>`
  reasoning handling across OpenAI/OpenRouter streams and Stops, Settings
  listing counts, and delegated turn output limits.

## 0.0.3

### Breaking changes

- **Run detail API:** an operator run's detail now gives `kind` at the top
  level of the response. Clients should read it there. The response carries
  only the fields for that kind of run.
- **Settings API effort choices:** `SettingsResponse.model_effort_choices`
  and `ProviderCapabilitiesResponse.effort_choices` replace the two lists of
  effort levels. Each choice includes `switch_on` and `listed_default`.
  `SettingsResponse`, `SaveSettingsRequest` and the catalogue baseline also
  gain `default_model_automatic`.
- **Stricter model rows in `config.toml`:** check the following before
  upgrading from 0.0.2.
  - Fix or remove unknown keys in model rows and their capabilities, such as
    a misspelt `offerred`. Swage now refuses them when loading the
    configuration.
  - Remove `short_replies = true` or set it to `false` for providers other
    than OpenAI Responses, the only protocol that carries a reply length.
  - Add a model row naming the provider if two configured providers could
    both serve a key used by `models.default`,
    `context.diagnosis_reader_model` or `context.diagnosis_synthesis_model`.
    For example, `local/sub/alpha` is ambiguous when both `local` and
    `local/sub` are configured.
- **Models that are no longer offered:** if a model drops out of the
  catalogue or is switched off, the composer waits for you to choose
  another. A message sent before you choose another model is refused and the
  refusal names the model. The same applies to an agent whose definition
  chooses a model that is no longer offered. A request for a model that no
  configured provider serves is refused with “no provider is configured for
  model '…'”.
- **Generated secrets:** `POST /api/secrets/generate` refuses lengths above
  1,024 characters.

### Added

- **Provider wrappers:** a plugin can declare
  `[[provides.provider_wrappers]]` and register
  `swage.provide.providerWrapper(name, { request, reply })`. A placed
  wrapper sees requests without the provider's credential. It can pass a
  request through, rewrite its body and headers or stop it with a reason. It
  reads the reply as it streams back.
  - Wrappers cover turns, summaries, `swage.complete`, pinned routes, voice,
    plugin model providers and model-listing reads. Codex turns bypass them.
  - Place or remove wrappers by editing `provider-calls.toml` in the data
    root and restarting the gateway. The gateway creates the file empty on
    first start and refuses to start if it is unreadable, places a wrapper
    twice, or is anything but a regular file with no other name: a
    symlink, a directory or a hard link at that path stops the start.
    Placement is available only through this file.
  - If a placed wrapper cannot run because its plugin is uninstalled, the
    installed revision differs or the plugin failed to load, every provider
    call stops with a reason.
  - Settings → Providers shows placements as read-only, and the Plugins
    panel lists the wrappers each plugin provides. The audit trail records
    every stop and rewrite, including request headers and reply bytes.
  - A package that provides a wrapper cannot hold grants or provide other
    kinds of capability. Its settings cannot vary by model.
- **Action-level approval for plugin tools:** `action_argument` in
  `[[provides.tools]]` names the argument that identifies the action. Swage
  asks for approval per action and reports a missing required argument by
  name.
- **Reasoning switches:** Settings offers Off and On for models whose only
  effort control is a reasoning switch. Tools identify these models with
  `effort_switches_reasoning: true`. OpenRouter uses its own
  `reasoning.enabled` field. If a listing declares reasoning mandatory,
  requests cannot switch it off.

### Changed

- **Upgrading from 0.0.2:** a data root made by 0.0.2 opens with its stored
  data and configuration, subject to the configuration checks above. When
  the store needs rebuilding, `swage gateway start` reports the rebuild and
  completes it before starting the gateway. The original store is read-only
  until the rebuild succeeds, so a failure or interruption leaves it intact.
- **Unsupported store schemas:** Swage refuses the 0.0.1 schema and any
  schema this version does not recognise. It keeps the original store,
  log and any running gateway intact. The refusal identifies the schema
  where it can and tells you what to do.
- **One gateway per data root:** only one start can hold a data root at a
  time. `swage gateway restart` checks the store before restarting a systemd
  service and waits for a gateway that is still rebuilding its store.
- **Default model:** if you have yet to choose a default, Swage picks one
  from the listings and stores it in `model-listings.json`. It picks again
  if the listing drops that model. Settings identifies the automatic choice.
  Choosing any model there, including the current one, makes it your default
  and keeps it offered even if its listing later drops it.
- **Hand edits to `config.toml`:** reading provider listings leaves the file
  intact, including comments and hand edits awaiting a restart. A save that
  would make no change also leaves it intact.
- **Refused provider changes:** when Settings refuses a provider change
  because it would break topic or agent configuration, it names every
  affected file.
- **Model menu:** the composer shows each model's display name from its
  listing. An open conversation keeps its own model unless you pick one from
  the menu.
- **API and CLI turns:** an API message submitted while another turn is
  running gets its own pollable turn ID. When `swage run` needs approval, it
  exits with the call and its arguments as JSON and a link to the
  conversation where you can answer.
- **Switching providers mid-conversation:** conversations can continue on a
  model from another provider. Swage converts tool call IDs, tool results,
  reasoning blocks and runs of consecutive messages into the form the
  receiving provider accepts.
- **Prompt caching:** each message carries the time its turn began. Later
  turns resend earlier requests unchanged so that providers can reuse their
  prompt caches.

### Fixed

- **Inline reasoning:** a leading `<think>…</think>` block in a reply from
  a server on the `openai` or `openrouter` protocol is displayed and
  stored as reasoning.
- **Tool-round summaries:** the model summarising earlier tool rounds sees
  the request those rounds answer. The request stays in context when
  delivered material is included.
- **Stopping a turn:** Stop saves the partial reply when a tool is running
  before recording the turn as stopped.
- **Gateway restarts:** after the gateway restarts, the conversation shows
  when the previous shutdown interrupted a turn.
- **Branches:** a branch shows each copied turn's ending and the outcome of
  its calls.
- **Calls sharing an ID:** each call retains its own sub-calls and full
  result even when two calls share an ID. Calls blocked by a hook or denied
  by the user appear separately.
- **Provider error frames:** OpenAI-compatible streams that end on an error
  frame retain any reply text received before the error and display the
  provider's message.
- **Run history after deleting a topic:** run history and schedule run
  details remain readable, and turn details show the recorded failure.
  Deleting a topic also clears its plugin enablement.
- **Workflow budgets:** budgets count spending by failed and interrupted
  workers. An incomplete worker's count appears as a lower bound, and a
  `minEffort` of `off` allows reasoning-switch models.
- **Generated passwords:** passwords are generated at the requested length.

## 0.0.2

### Breaking changes

- **Existing data roots no longer open.** The storage schema changed, so a SQLite store from an earlier build fails the schema check. Start with an empty data root by pointing `SWAGE_HOME` at a fresh directory. The old root stays untouched and still opens with the build that created it.
- **Browser page actions use `browser_act`.** Replace `browser_click`, `browser_type`, `browser_select` and `browser_scroll` with `browser_act` in agent grants and approval settings. The `browser_actions` bundle already grants it. Pass `action` as `click`, `type`, `select` or `scroll`. For `select`, pass `option` in place of `value`. Remembered approvals apply to individual actions, so allowing clicks no longer allows typing.
- **Effort and reasoning settings a provider cannot honour are refused at load.** If the gateway refuses to start or Settings refuses a save, the error names the field to remove from `config.toml`:
  - A model's `default_effort` when it has no effort control its provider can send.
  - An effort control the provider's adapter cannot send, such as a thinking budget on Anthropic or OpenAI, or named levels on Gemini.
  - `reasoning_replay` on a Codex or plugin-provided model.

### Removed

- The Discover grid in Settings → Providers is gone. Every model a provider lists is offered automatically.

### Changed

**Models and providers**

- **Every listed model is offered automatically.** Each model row in Settings has an **Offered** switch. Switching it off dims the row and hides the model from the default-model choices and the composer's model menu. The choice persists across listing refreshes. The default model's switch is locked on.
- Provider listings are stored in `model-listings.json` beside `config.toml`, which keeps your own choices. The first provider's listing is read as soon as it is saved. Listings are read at start-up and hourly, and **Read listing** refreshes one on demand. A model dropped from its listing is marked missing.
- Model capabilities such as output limits, image and tool support, and reasoning replay come from the listing where available. You can override them per model.
- Native Anthropic endpoints and Google providers list their models. OpenRouter reads from the provider's own Base URL with the key a turn would send and fails under the same conditions as a turn.
- Settings offers only effort levels the provider will send. Claude models offer their documented levels, including `xhigh` where available, and offer **Off** only where thinking can be switched off. Claude models without effort support offer no levels. The composer's menus are labelled **Effort** and **Model**, and the effort menu's empty choice reads **Model's default**.
- Settings model rows expose **Supplied reasoning** (Accepted / Not accepted) and **Reasoning before the last message** (Dropped / Kept). Both were previously set by editing `config.toml` and restarting.
- Newer OpenAI models on `api.openai.com` are asked for short replies. A model's `short_replies` setting overrides this.

**Tools and the browser**

- **Tool results can carry images.** Any tool, including plugin and script tools, can return images. Models that read images receive recent results, including the browser's after-action screenshot, as images. `[tools] recent_result_images` controls how many are sent, with a default of three. Older images are represented by their paths. You can set image support per model, and models that cannot read images receive none.
- The browser keeps the current page when a site is refused or left unanswered and moves on as soon as the site question is abandoned. It masks registered secrets echoed by a page and suppresses screenshots while a typed secret or an unreadable frame is on the page.
- `url_fetch` honours the page's declared charset and the configured output limit. Accented characters survive on Latin-1 and Windows-1252 pages.
- `file_search` reports an error when it cannot read the requested directory.
- A refused tool call tells the agent why the call did not run.

**Plugins**

- Installing a plugin from Settings → Plugins or `POST /api/plugins` enables it for the whole install by default, with an option to enable it for one topic.
- Agents can list, install, enable and disable plugins with `plugin_package`. Each change goes through the session's approval review, which shows the package's grants, tools, hooks and placements. An agent can install only from a folder the session may already read.
- `DELETE /api/plugins/{name}` removes a plugin, stops its running work and clears its enablement, secret bindings and settings. Archived packages and audit history are kept, so reinstalling starts at the next revision with fresh settings. Shipped plugins cannot be removed.
- Settings → Plugins lists each declared placement and whether it was placed or refused. Sections with `varies_by = "model"` show a default and a per-model override. The settings API and `plugin_settings` tool take an optional model key.
- Plugin reply controls can return `fresh_reply` to start a fresh reply on a new branch, as **Ask again** does. The client route returns `ReplyControlOutcome`, with `started_reply` naming the branch and turn.
- Context programs and tools can call `swage.model()` to see whether the model reads images. A step can supply reasoning on an assistant message. Models that accept it receive it, and the record shows when it was left out.
- A slot handler can run one agent turn through the host. Handlers receive the turn's position in its conversation.
- `turn_end` hooks also run for stopped, vetoed or refused turns, turns ended early by a step, and turns run by a delegated child or the memory curator.
- The memory curator ships as a plugin in the turn graph's `curator` slot, so another plugin can replace it.

**Conversations and the web UI**

- Queued messages appear below the reply they are waiting on, in queue order.
- A message the gateway never confirmed can be resent or cleared while keeping the composer's draft.
- Branching from a reply partway through a turn leaves out that turn's later tool calls, final reply and failure.
- The conversation address follows the selected branch, so reloads and links open that branch. Source messages cited by memory open on their original branch. Retry is hidden on abandoned branches.

**Running the gateway**

- The CLI's start and lifecycle commands work on machines without a system certificate store.
- A relative `SWAGE_HOME` is resolved to an absolute path so saved tool-result images reach the model.

## 0.0.1

### Breaking changes

- **Existing data roots must be rebuilt.** Swage refuses to open a database whose schema differs from its own, including one it upgraded in place before, and names the data root to rebuild. The schema changed again in this release (tool-call arguments and the text kept with each tool round), and there is no migration during the private alpha. Start from a fresh `~/.swage`, or point `SWAGE_HOME` at an empty directory.
- **Projects are now topics and shared work views are now surfaces** everywhere: storage, API routes, tools, events, config directories (`~/.swage/topics/`), the UI and the docs. No aliases are kept, so recreate your topic configuration under the new names.
- **Surfaces belong to sessions.** Topic-local surface templates are replaced by a shared surface library. Surfaces are listed and created per session (`/api/sessions/{id}/surfaces`). A schedule can deliver to a surface only when it continues the session that owns it.
- **The default topic is gone.** A conversation can start without a topic, in the general scope (`~/.swage/general/`). Move anything you kept in the default topic into a real topic or the general scope.
- **bubblewrap is now required.** Per-turn sandboxing is on by default. Install bubblewrap, or set `[sandbox] enabled = false`, in which case turns run without the sandbox and record a degraded execution boundary.
- **Remote clients must pair.** A gateway bound beyond loopback serves another machine only after that machine pairs. Run `swage gateway pair` on the gateway's machine and enter the one-time code in the web UI, the desktop app or `swage run --pairing-code`. Loopback stays tokenless. `[server] access = "warn"` or `"off"` relaxes the gate for the whole install.
- **The built-in Codex app-server provider (`protocol = "codex"`) is disabled.** Configuration that names it does not load. Reach Codex models through an OpenAI-protocol provider instead.
- **Stricter configuration loading.** Unknown keys in `[tools.search]`, `[generation.presets.*]` and `[models.entries.*.capabilities]` are refused, as are unsupported search `provider_type` values and the unused search `api_key`. Asynchronous turn submissions reject unrecognised fields. Remove such keys and fields before upgrading.
- **`workspace.path` is removed.** Attach workspaces to a topic instead. Workspace attachments and managed scratch roots now define where tools work.
- **Plugins are installed packages.** The executable-per-call plugin tool and `tools.plugin_directory` are gone. Repackage a plugin as a directory with a `plugin.toml` manifest and a script, then install it from Settings → Plugins or `POST /api/plugins`.
- **Workflow scripts and context assemblies run on V8.** The QuickJS engine is gone. `eval`, `Date`, `Intl`, WebAssembly, shared memory and `Math.random` are absent or fail, so remove them from your scripts. On a JavaScript assembly, `render()` exists only on template-backed elements.
- **Device presence uses device names.** The presence APIs and protocol types identify attached devices, and the routes and fields named after machines are removed.
- **Gateway lifecycle commands are renamed.** Defaults use `set-defaults` and `clear-defaults`, and shell completions come from `generate-completion`.
- **Global configuration edits need a restart.** A hand edit to the global `config.toml` applies at the next gateway start, while Settings saves apply at once. A topic's or agent's `config.toml` and `instructions/` are still read at each turn.

### Removed

- The terminal client (`swage chat`) is removed. Use the web UI or the desktop shell.
- The conversation socket's `cancel` frame is removed. Stop a turn with `POST /api/conversations/{id}/cancel`, which works whichever client holds the socket.

### Added

**Conversations and sessions**

- The web UI opens on a list of recent sessions across every topic and the general scope. It has a topic filter, an archived view and a **New session** control at the top. Sessions started by automation (schedule runs, workflow workers, delegated children) are grouped under the conversation or schedule that started them.
- Choose the topic, or none, and the agent when you start a session. Nothing is created until the first message is sent.
- Sessions with no messages for `[sessions] archive_after_days` (default 7) are archived. Sending a new message returns them to the list.
- Attach files, folders and PNG or JPEG images in the composer. Images reach every provider that supports vision.
- Choose a reasoning effort for a new conversation from the composer, or keep the model's default.
- Messages sent while a turn is running are queued and shown once, in order.
- An approval prompt stays pinned at the foot of the conversation while it waits. Allow and Deny are reported plainly to the model.
- A provider refusal stays visible in the conversation, with a way to retry or change the request.
- Sessions read the standard `AGENTS.md` guidance from the Swage config root and from each trusted attached workspace.

**Agents and delegation**

- Durable agent definitions can be created and edited from Settings or in conversation, with every change kept in configuration history.
- Delegation chains stop at a configurable depth (`sessions.max_delegation_depth`, default four levels).
- A delegating agent can come back to a named child session later.
- Named task definitions bundle instructions, an output contract, a model preference and narrowed permissions for a dispatch.
- Unattended turns stop after repeated identical failing tool calls (`[tools] max_identical_failures`, default 3).

**Models and providers**

- Configure providers in Settings → Providers. Any OpenAI-compatible endpoint works, and credentials are labelled by where they are stored.
- A turn goes only to its selected model's own provider. When that provider fails, the turn fails with an error naming it instead of being answered by another model.
- Each model can send its earlier reasoning back on later turns ("Earlier reasoning" in Settings → Providers, `capabilities.reasoning_replay`), for Claude, GPT and Gemini. The replayed reasoning counts towards the context budget.
- A `model_list` tool lets an agent see the models it can use, with their families and effort levels.
- Anthropic turns default to each model's documented output limit.
- A provider credential that would be sent over plain `http://` to another machine is recorded in the audit trail. `plaintext_credentials` can refuse such requests or allow them without the record.

**Context and memory**

- The compaction threshold is configurable (`[context] compaction_threshold`).
- A session that keeps hitting the same failures continues on a successor built from a diagnosis of what went wrong.
- Settings → Memory lists every memory page and lets you change memory by instructing the curator.
- The turn context inspector shows each turn's full provider requests, its effective model and effort, and the permissions it ran with.

**Tools, sandbox and security**

- Each sandboxed command can read everything the host can see except private paths such as keys, credentials and the gateway's data root. It can write only to the workspace, temporary space, build caches and attachments granted write.
- Sandboxed git uses your own configuration, SSH agent and credential helpers. Commits are signed on the host with your key, and no key enters the sandbox.
- `sandbox.network` can cut a turn off from the network or put it behind a recording proxy with an allow-list of hosts.
- Python runs under the turn's sandbox and permissions.
- Settings → Security shows and edits the sandbox, approval prompts and the access gate for the install and for each topic. Changes apply on the next turn.
- An unattended session's request for access beyond its grants is refused unless an optional judge model allows it (`[judge] model`).
- `file_write` can append. Browser clicks, typing and scrolling no longer ask for approval. Large browser pages are cut down so that their main content survives, and the full snapshot is saved.
- Stopping a turn ends a shell command running inside the sandbox.

**Surfaces**

- Save surfaces to a shared library (`/library`) with a name, description and tags, and add them to any session. A topic can open chosen library entries in each new session.
- Each open surface has its own address, carries the live conversation beside it, and takes notes on its modules that either party can leave or resolve.
- Agents can edit part of a module without resubmitting the whole module.

**Plugins**

- Install plugins from Settings → Plugins, and enable them for the whole install or for one topic. Each plugin runs in its own V8 isolate, or as a brokered process, under the grants it declares.
- Plugins can fill or hook steps of the turn pipeline. Settings → Turn graph shows that pipeline, and `/api/turn-graph` serves it.

**Workflows and automation**

- Agents can write, save, revise and run workflow scripts that fan out agent calls. A workflow written in a conversation can never send anything off the machine.
- Workflow scripts can:
  - keep a worker open across turns;
  - set a fallback model, a minimum effort and a timeout for each call;
  - place workers in a chosen directory or an isolated git worktree;
  - wait on external events or raise a decision for an agent to answer;
  - park during long waits and resume after a gateway restart;
  - enforce token budgets for each provider.
- A finished run accounts for every worker it dispatched. A run that never returned still shows its completed workers' output as partial results. The run's view is at `/workflow-runs/{id}`.
- Scheduled sessions can run without a topic. Agents can route schedule output to channels, local storage, webhooks or a surface, and a schedule records why it delivered nothing when it skips.
- The Operator view updates live. It shows running sessions and runs with their agents, marks sessions waiting on your approval, and stops or cancels work, delegated children included.
- Settings has a read-only Channels tab and a read-only history of configuration changes, assembly decisions and variant selections.

**Running the gateway**

- On Linux, `gateway restart` restarts a gateway running as a systemd service through that service.
- Detached gateway starts accept `--log-file`.

### Fixed

- File search, read and edit recognise binary files from their first 8 KiB instead of reading them whole, so searching near large model weights no longer exhausts memory.
- Provider errors that retrying cannot fix, such as an unknown model or failed authentication, end the turn at once.
- PEM private keys are redacted whole.
- The sandbox starts when its runtime directory is under `/tmp` or has a long path.
- An interrupted timer wait resumes with the time it had left.
