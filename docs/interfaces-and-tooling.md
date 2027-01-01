---
description: Provider setup and credentials, protocol selection, network access, Settings, turn inspection, conversations, surfaces, devices, schedules, email, Telegram, gateway lifecycle, recovery exports, API reference, voice, tools and plugins
---

# Interfaces and tooling

Use this reference to configure gateway access and providers, operate
sessions, workspaces and devices, or look up the API and plugin interfaces.

- **Setting up:** [network binding and pairing](#network-binding),
  [providers and models](#provider-setup), [Codex, Antigravity and Claude
  subscription](#providers-that-run-an-installed-program), [keys and other
  credentials](#provider-credentials), [voice](#voice-capabilities).
- **Working in the web UI:** [sessions](#recent-sessions),
  [branches](#conversation-branching), [commands and
  skills](#commands-and-skills), [email](#email), [images](#image-attachments),
  [reference material](#reference-material), [surfaces](#surfaces), [a workspace whose
  folder has moved](#workspace-relinking), [the memory
  tab](#settings-memory-view).
- **Working while you are away:** [schedules](#schedules),
  [Telegram](#telegram), [delivery targets](#delivery-targets).
- **Seeing what happened:** [the record](#the-record), [a turn's
  context](#turn-context-inspector), [how turns
  end](#turn-completion-states).
- **Running a gateway:** [lifecycle](#gateway-lifecycle),
  [devices](#devices), [recovery exports](#recovery-exports), [outbound
  connections](#outbound-connections).
- **Building on Swage:** [running a prompt from the command
  line](#run-a-prompt-from-the-command-line), [the API](#api-reference) and
  [its errors](#api-error-contract), [building from source](#build-commands).
- **Writing a plugin:** [plugins](#plugins), [the turn
  graph](#the-turn-graph), [the tools a gateway offers](#gateway-tools).

For a source build, follow the [README quick start](../README.md#quick-start),
including its `PATH` step, before running the CLI examples on this page.

## Network binding

The gateway listens on one address, set by `host` and `port` under `[server]`
in `config.toml`. They are `127.0.0.1` and `3000` until you set them, so only
the machine it runs on can reach it.

### Configuration

Set the address in `config.toml`:

```toml
[server]
host = "192.0.2.10"
port = 3000
```

Or override per invocation with CLI flags:

```bash
swage gateway start --host 192.0.2.10 --port 3000
```

Both `--host` and `--port` are accepted by `gateway start`, `gateway restart`,
and `gateway set-defaults`. The last command saves defaults which `start`,
`restart`, `status`, and `stop` reuse, and so does [`just
install-lan`](#install-a-build); `gateway clear-defaults` removes them. Each
of host and port comes from the first of these that gives it:

1. the command's own flag;
2. for `gateway restart`, the flag the running gateway was started with;
3. the saved defaults;
4. `[server]` in `config.toml`;
5. `127.0.0.1` and `3000`.

So an address you change in `config.toml` has no effect while a saved default
names another. For systemd-managed gateways, the [service restart
rules](../README.md#lifecycle) apply instead of per-call overrides.

Detached starts write output to the data root's `gateway.log` and print that
destination after startup. Pass `--log-file PATH` to choose another file, or
`--foreground` to leave the process and output attached to the terminal.

### Bind address resolution

If `host` is not an IP address or the port is already in use, the gateway
exits and says so. With `port` `0` the system picks a free port. The gateway
records the address clients should use, with the port it was given and, where
it listens on every address, the loopback one, so commands such as `swage
gateway status` find it.

### Pairing beyond loopback

Bound to loopback, the gateway asks nothing of a request. Bound to any other
address, it serves a request from another machine only when the request
carries the gateway's token. Bound to one address, it serves its own machine
without the token, from any address that machine holds: Docker, for one,
makes a request to its bridge's address (`172.17.0.1`) arrive from another.
Bound to every address (`0.0.0.0` or `::`), it serves its own machine without
the token over loopback only, so a request from its own machine to its
network address carries the token like any other.
Liveness (`/api/health`), the access status (`/api/access`) and pairing
itself (`/api/pair`) answer anyone, and the web UI's own files load
unpaired so the page can ask to pair. A device's link
(`/api/devices/connect`) needs no gateway token either: the device proves
itself with its registered shared token, and the gateway refuses the link
without it.

On any binding, the same-origin check applies to WebSocket upgrades and
requests other than `GET`, `HEAD` and `OPTIONS` that carry an `Origin`.
The gateway accepts the web UI's `page_token` on a socket or
`x-swage-page-request` header on other changing requests. The UI reads the
socket token from `/api/page-token`, and the gateway generates a new one
at each start. Without a recognised page marker, the gateway accepts
`Sec-Fetch-Site` values of `same-origin` or `none`. If that header is absent,
it compares the host and port in `Origin` with `Host` or
`X-Forwarded-Host`. A request that fails the check receives a 403. No route
changes anything under the methods it leaves out.

A request a browser makes ahead of a click, which it marks with
`Sec-Purpose: prefetch`, receives a 403 on any binding. The page loads as usual
when it is opened.

A proxy must pass `Origin`, `Sec-Fetch-Site`, the socket's `page_token`
query and the `x-swage-page-request` header through unchanged. If the proxy
connects to Swage over loopback, or runs on the machine of a gateway bound to
one address, pairing does not protect clients behind that proxy. Restrict access at the proxy
itself.

The gateway generates the token on its first start, in `gateway-token` in the
data root, readable only by its owner. All clients share it. A client gets it
by pairing once:

1. On the gateway's machine, run `swage gateway pair`. It prints a one-time
   code that expires after ten minutes; codes are issued only to requests from
   that machine. Five wrong codes, from any client, spend every outstanding
   code, so a code cannot be found by trying them all; if a code you entered
   is refused as not found, issue a new one.
2. Enter the code on the other device:
   - **Web UI** — the page shows a pairing prompt when the gateway refuses
     it. Pairing sets a cookie the browser keeps for 400 days.
   - **Command line** — `swage run --url http://<gateway>:<port>` asks for
     the code on its terminal, or takes it as `--pairing-code <code>`.
   - **Desktop app** — it shows the web UI's pairing prompt when it opens a
     network gateway unpaired.

Each client remembers the token for that gateway and sends it with every
request, HTTP and WebSocket alike: the command line in `client-pairings.json`
in its own data root (`SWAGE_HOME`, by default `~/.swage`), the desktop app in
`gateway-pairings.json` in its profile directory, and the browser as its
cookie. The browser pairs again after its 400 days; the other two are not
asked again.

To shut out a client that has paired, such as a lost phone, delete
`gateway-token` on the gateway's machine and restart the gateway. It makes a
new token, and every client you still use pairs again.

The gate is one setting for the whole install, `[server] access`, set under
**Settings → Security**:

| Value | A request from another machine without the token |
|---|---|
| `token` (default) | is refused with `401` |
| `warn` | is admitted and logged as a warning |
| `off` | is admitted |

A change applies at once, without a restart, and is recorded in the audit
trail when it is saved. A client given a pairing code while the gate warns
still pairs, so it stays admitted when the gate goes back to `token`.

The gate is not authentication for the public internet: bind only to a
trusted private network, such as a LAN segment or a tailnet.

The host machine's own firewall must also permit inbound connections on the
chosen port — a correctly bound gateway is unreachable from the LAN if the
firewall drops the traffic.

## Run a prompt from the command line

`swage run` sends one prompt to the gateway in a new conversation and
streams the reply to stdout:

```bash
swage run "Summarise what changed in this repository this week."
```

Without a prompt argument it reads one line from stdin. `--model` names a
configured model key for the conversation, and `--url` names a gateway other
than the running one this machine knows of (the default is the one in its
runtime metadata, or `http://127.0.0.1:3000`). A browser can view the same
conversation while the command runs.

With a [voice provider](#voice-capabilities) set up, `--audio-input FILE`
sends what is said in an audio file as the prompt, in place of any text you
give. `--audio-mime-type` names the file's type, `audio/wav` unless you say
otherwise. `--audio-output FILE` saves the finished reply as speech, in the
voice named by `--voice` and the format named by `--audio-format` (default
`wav`).

A skill name such as `/research` anywhere in the prompt activates that skill,
as it does in the chat ([Commands and skills](#commands-and-skills)).
The run is unattended: a call that waits for your yes does not run, and its
question is left with you in the conversation (see [Agents and
permissions](agents-and-permissions.md#a-question-that-waits)). Where the turn
itself stops for a question, the command prints the question and the address of
the conversation (`<gateway>/conversations/<id>`), and exits non-zero; open
that address in the web UI to review and answer it. If the provider cuts a reply short, the command
keeps the partial reply on stdout and reports the incomplete turn on stderr.
Any ending but a completed reply exits non-zero.

What the command prints has the values of stored secrets masked, as an open
conversation has. Where the agent's configuration sets an output schema, the
command prints the reply whole at the end, since the model may be asked to
answer again.

Programmatic clients can follow their own submission the same way, on a
WebSocket at `/api/turns/follow`. Read the submission ID in `ready` before
sending a `submit` frame, and send nothing after it: a further text or
binary frame closes the stream. If the
connection drops after `ready`, poll `GET /api/turns/{turn_id}` with that ID
to recover the outcome; a 404 means the gateway never accepted the
submission. Closing the connection leaves the accepted turn running or
queued.

## Outbound connections

Every HTTPS and secure WebSocket connection the gateway opens uses the same
TLS settings: calls to model providers, model listings, web fetches,
channels and deliveries. So do `swage run` and a device's link to a
gateway. These connections trust the certificates your system trusts.

They prefer post-quantum cryptography wherever the server allows it:

- The key exchange tries hybrid post-quantum ML-KEM first, then the other
  ML-KEM groups, then the larger elliptic curves (P-384 and P-521), and
  only then X25519 and P-256.
- A server whose certificate is signed with ML-DSA is accepted, and
  servers are asked for an ML-DSA signature first.
- Cipher suites built on SHA-384 come before those built on SHA-256.

A server that offers only classical algorithms still connects, over
TLS 1.3 or TLS 1.2. A TLS 1.3 server without post-quantum key exchange
takes one extra round trip to agree, because Swage's first offer holds
only the post-quantum key; a TLS 1.2 server picks from the list Swage
offers, with no extra round trip. Every connection opens with that
post-quantum offer, even to a server that agreed a classical key exchange
last time, so a server that has since added post-quantum key exchange is
met with it.

### Older servers

Swage connects with nothing to set to any server that a current Windows,
Debian or Ubuntu would connect to for the programs it runs. That includes one
with nothing newer than TLS 1.0 or 1.1, and one with only older algorithms:
RSA or finite-field Diffie-Hellman key exchange, AES-CCM or CBC cipher suites,
or SHA-1 signatures. Swage asks for its usual algorithms first and for the
older ones only when a server has none of those, so a server that is brought
up to date is met on its new algorithms from the next connection. Someone on
the network between can stop a connection from being made, but can't bring a
server down to an older TLS version than the newest it has.

A server too old even for those systems is refused, and the error says what it
offers. That is one whose only cipher suites use RC4, for instance, or whose
key is an RSA one shorter than 1024 bits. You can have Swage connect to it all
the same:

1. Open **Settings → Tools** and find **Old servers**.
2. Add the server on a line of its own, as `printer.example`, or as
   `printer.example:8443` where its port is not 443.

The change takes effect on the next connection, for that server and no other.
It gives up some protection: someone on the network between Swage and the
server could read or change what is sent, passwords and keys included. The
server's certificate is still checked. To take it back, remove the line; Swage
closes any connection that needed it.

For `swage run` or a device whose gateway is behind such a server, add it to
`config.toml` on the machine the command runs on:

```toml
[connections]
old_servers = ["gateway.example:8443"]
```

A device that is already running takes up a change to that file within a few
seconds.

A server is refused whatever you add if it has only SSL 3.0 or older, or only
cipher suites that use single DES, are export-grade, encrypt nothing or check
no certificate.

Two kinds of connection keep their own TLS and are not covered:

- The desktop app's connection to its gateway, which its built-in browser
  engine makes.
- The programs Swage runs: git, the browser that
  browser tools drive, and any other command an agent runs or plugin
  process Swage starts. Each uses the TLS it was built with.

From a source checkout, `just data-root-algorithms <data root>` names the algorithm of each hash
and key Swage keeps in a data root that protects something, and fails on
one other than SHA-384 or SHA-512 for a hash. A key or certificate of your
own under the data root's `secrets` directory keeps the algorithm you chose:
the check names each one, every key in a file that holds several, and fails
on none. Anything it could not read, it lists as unread and counts in its
last line. Unread entries do not fail the check, so read that count before
taking a pass to cover everything in the data root.
Swage creates no public keys or certificates of its own. The check
writes nothing in the data root.

## Settings memory view

The **Memory** tab in Settings lists every memory page — general and
per-topic — and lets you read any page in full. A chat box at the bottom of
the tab changes memory by sending an instruction to the curator, the
built-in agent that keeps memory pages and reads each conversation for
things worth keeping once it falls quiet. The curator carries out the
instruction, and its reply appears in the same view beside every page it
changed.

The curator's background notices link directly to the page they name:
clicking a notice opens the Memory tab with that page selected. The link
carries both the scope (general or the topic's id) and the page reference,
since a reference alone does not identify a page across scopes.

The curator cites where each fact came from as
`(conversation <id>, message <n>)`, or as
`(conversation <id>, branch <thread id>, message <n>)` for a message said on
a branch. In a page opened on the Memory tab, each such citation is a link:
it opens that conversation, on the branch where the citation names one and
on the main thread where it names none,
scrolled to the message and outlined so you can find it. A fact that an
instruction given in the Memory tab states is cited as
`(settings instruction, <date>)`, the date the instruction was given; that
citation is plain text, not a link.

The Memory tab is the only place in Settings to read memory pages. You
cannot edit a page there by hand: every change goes through the curator.

In a conversation, ask the assistant to remember, correct or forget
something and it changes memory itself, then says in its reply which page it
changed and how. It adds to a page with `memory_save`, changes or takes out
one passage with `memory_edit`, and removes a page whole with
`memory_delete`. What a save or an edit adds is cited to your message, in the
same form the curator cites in; where the reply answers several of your
messages at once, sent while an earlier reply was still running, it is cited
to the conversation instead. The curator still reads the conversation once
it falls quiet; most of what you say needs nothing from the assistant.

Additions and edits made to a page at the same moment each keep the others.
A deletion removes whatever the page holds when it runs, an addition made
just before it included. An addition made after it opens the page afresh,
without the deleted text. The curator rewrites a
page whole, so its write names the revision of the page it was built from and
goes through only while the page still stands at that revision. A page
changed, opened or deleted since then is left as it stands, and the curator
reads it again before writing.

Each change, the curator's and the assistant's, is in the record as a
`memory_entry` event: `memory_entry_written` for a page written, opened, added
to or edited, and `memory_entry_deleted` for a page removed, which keeps the
summary and text the page held.

**Settings → Tools → Memory curator** switches the curator off. Off, it
runs no pass over a quiet conversation; an instruction given in the Memory
tab still runs, because the operator asked for it. Switching off the plugin
that fills the curator slot (shipped as `memory-curator`), for the install
or a topic, stops both there. No pass begins after either switch, on a
later branch of the same conversation included. A pass already running
when the curator is switched off finishes. Switching off its plugin also
reaches a pass whose turn is open but has not yet handed its brief to the
plugin: that pass fails, saying the plugin is switched off. One that has
handed it over finishes. Beside the switch,
**Memory curation** sets how many minutes a conversation must be quiet
before a pass.

Swage looks for quiet conversations as it starts, and again a minute after
it finishes each time, and begins at most three passes each time, one after
another. A gateway started over many conversations with something unread works
through them a few at a time, the ones you spoke in last first. Each pass runs
on the model the conversation it reads would use for its next reply, so
choosing another model for a conversation changes it for the passes after
that. To give memory a model of its own, set `default` under `[models]` in the
curator's own `config.toml`, which is in
`general/agents/memory-curator/` for conversations in General and
`topics/<slug>/agents/memory-curator/` for a topic's. A topic's default model
and your own are not models for memory. If the conversation's model is switched
off or no longer offered, the pass fails as a message sent there would, and
nothing is sent to another model. An instruction you give in the **Memory**
tab belongs to no conversation. It runs on the model in the curator's own
`config.toml`, or else on the topic's default or yours. A pass that
fails is not tried again for at least five minutes, and that wait doubles with
each further failure, up to six hours. If you stop a pass, Swage waits until
you or the agent say more in that thread. The next pass reads the messages
you stopped it reading together with the new ones.
An archived conversation gets no pass.
When a new turn brings it back, the next pass reads whatever was left unread.

## The record

**Activity → Record** shows the local audit record under **Events**, with
filters for session, entity and event kind. Recorded tool calls
(`tool_call`) show their arguments and result. Recorded model completions
(`completion`) show the model, stop reason, token usage and returned content,
including responses that hit the output limit. Both name the session they
ran in. An entry with returned content shows it under **Output**.
**Model calls**, **Setting changes**, **Variants chosen** and **Turn
context** are the record's other views.

**Model calls** lists every call to a model that a session caused: its own and
those of the agents it delegated to, the workflow runs it started and the
memory passes that read it. **Model calls** in a session's actions menu opens
the list for that session. Where the session had a schedule made, the calls
its runs caused are listed too. Each call shows whose work it was, a
workflow's worker by the name its workflow gave the work and the run it is
part of with what that run was given, what it was
for (an agent's turn, a summary of earlier conversation, a schedule's or a workflow run's check, and so on), its model,
its tokens, what the provider's prompt cache served and wrote, its cost and
how it ended; **View record** opens the call's whole record. With the session
field left empty the list is of the calls that belong to no session. A call
recorded before purposes were says **Not recorded**. A request the provider
refused and Swage corrected and sent again is two calls, since the provider
may charge for each, and a call that ended before anything was sent, as when
it was stopped or its provider could not be reached, says **Not sent**. A call
that the work of several sessions asked for is listed for each of them, and
names the one it is recorded under.

A turn that runs in a program installed on Swage's computer (Codex,
Antigravity or Claude Code) is the one kind whose
model calls the list cannot hold: the program sends its own requests to its
model, and Swage never sees them. Where such a turn is among what a list
covers, the page says so above the calls: how many turns ran in which
program, and what the program reported of the calls it made in them (how
many, the tokens they read, and what its prompt cache served and wrote). The
tokens the model wrote are counted by the turn, and are given for the turns
that hold a count of them for every call. Those figures are the program's
own account and are not in the list's totals. Each such turn is also in the
record under **Events**, as the event `installed_program_turn`.

A call's cost is the provider's own figure where it gave one, and otherwise
its tokens at the prices set for its model under `[pricing.models.<model id>]`
in `config.toml`: `input_price_per_mtok` and `output_price_per_mtok`, and for
input the cache served or stored, `cache_read_price_per_mtok`,
`cache_write_price_per_mtok` and `cache_write_long_price_per_mtok`, each in
microcents for a million tokens. The model id here is the name in the call's
own record, which is the one the provider answered with and may differ from
the model's key, by a date for instance. Where the price for writes kept
longer is left out, they are charged at `cache_write_price_per_mtok`. Any
other cache price left out prices that input as any other. A call that failed
or was stopped part way can have cost more than it had reported, so its cost
reads **at least**.

A turn that ran in an installed program is costed the same way, from the tokens
and cache use the program reported for each call it made in the turn. Codex and
Antigravity do not say how long a write to the cache is kept, so the price
for the longer lifetime applies to none of theirs.

A turn's cost, in its context, takes in every call known to have been made for
the turn, the calls plugins make as it ends included, whether the turn
finished, failed, was stopped or was refused before it ran. It says the cost is
not final while such a call may still come. Where a call was cut short or
reported no usage, its model has no price, or its provider left out a cache
count that your prices need, it says what the turn cost at least, or that the
cost is unknown. So does a turn that Swage itself stopped under, and one whose
installed program ended before it had finished: they count the calls on record
and those the program had reported. The cost is worked out once, at the prices
set when the turn started, and a price you add or change later leaves it alone.
The **Model calls** list prices each call as you open it, at the prices set
now.

An agent that Codex starts for a turn is paid for by that turn, so what Codex
reports of the agent's calls is in the turn's cost. The turn says what it cost
at least where Codex does not say which model the agent ran on, where that
model has no price, or where the agent was cut off, as one still at work when
the turn ends is. The turn's own token counts are those of its reply, and leave
the agent's out.

Each entry under **Setting changes** names the settings that changed, in the
words Settings uses for them, with their prior and new values. A setting of
one provider or model appears under it, as in "Models › local:fast › Default
effort". The whole prior and new objects are collapsed beneath the entry.

A completion's entry also holds what the provider's prompt cache did for
the call; see [Prompt cache](#prompt-cache).

The local audit store can keep a single copy of each base64 data URL payload
of at least 4 KiB, measured before base64 encoding, across events and
conversations. It does this for the events Swage's own services record, such
as each step of a turn. Events the database records itself when a record is
written or changes state — a turn, approval, remembered answer, scheduled run,
tool call, delivery or inbound channel message — keep their metadata whole, so
an image in a tool result is stored there in full. An event is also kept whole
when taking a payload out would leave its remaining text spelling a registered
secret. Swage masks registered secrets in the metadata before storing it and
restores the URLs when it serves the audit record. Deleting a conversation
removes the audit events filed under it and any payloads those events held
exclusively. The record of a model call that another conversation also caused
moves to that one. What is filed under no conversation stays, the record of
the deletion among it (see [What is
recorded](agents-and-permissions.md#what-is-recorded)). Archived conversations
retain their audit records.

### Prompt cache

Many providers keep the opening of a request for a while and charge less
for it when a later request starts the same way. Swage asks for this where
the endpoint takes such a request:

| Provider | What Swage sends |
|---|---|
| Anthropic | Marks on the system prompt, the message before the latest reply and the last message, each to be kept for an hour |
| OpenRouter | The same marks for every model but Gemini, for an hour on Claude models and for the endpoint's own default on others; the session's ID as the cache key for all |
| OpenAI Responses | The session's ID as the cache key |
| OpenAI Chat Completions | The session's ID as the cache key, to `api.openai.com` only; any other compatible endpoint is asked nothing |
| Google | Nothing |

A call made outside a session carries no cache key.

`GET /api/operator/prompt-cache` reports how it went for each provider and
model over the last 30 days, or over the number of days given as `?days=`.
It gives the calls judged, the input tokens sent and how many of those the
cache served or stored, and counts the calls by verdict. A call that failed
before the provider reported any usage is left out. `model` is empty for the
calls of an agent whose model Codex did not name.

| Verdict | The call |
|---|---|
| `served` | Was served all but a little of what the earlier request it extends should have left in the cache or, with nothing to compare it with, was served anything |
| `partly_served` | Was served some of that, well short of all |
| `missed` | Was served none of it, though its cache had not outlived any lifetime the provider stated |
| `lapsed` | Was served none of it, after the lifetime the provider stated had run out |
| `changed` | Differs from the closest earlier request before its own last part, so the conversation was sent again otherwise; `changes` counts where: `tools`, `system`, `settings` or `message <n>`, counting from 0. This comes before the verdicts above, even where the cache served an older, shorter request whole |
| `nothing_to_read` | Was served nothing, and no earlier request is known to have left anything to read, as with a conversation's first call |
| `unreported` | Came back with nothing said of the cache |

A request that differs only in its last part, as a branch from the same point
does, is not `changed`: it is judged on the longest earlier request it repeats
whole. Each call is compared with earlier calls of the same conversation,
provider and model that the gateway still holds in memory; a restart forgets
them. The web UI does not show this report.

## Turn context inspector

The last message of a finished turn, and any reply of its, carries a small
**Turn context** link in the web UI. Clicking it opens an inspector panel that
shows the assembly report for that turn: every context element the system
included, each element's token cost, the request that was sent, and anything
the assembly compacted, omitted or warned about. A turn that never reached
context assembly has no report, and the panel says so.

The inspector fetches its data from `GET /api/turns/{id}/context`. The
gateway writes the assembly report as a JSON snapshot while the turn runs.
The inspector shows the saved report and refreshes it while the turn is
running.

The panel opens with a summary line — the assembly's name, or the plugin
that composed the context in its place, the request's
total tokens and how long assembly took — and a table of elements, each with
its source, an estimated token count and, where recorded, its full text.
Messages a composing plugin wrote itself are a row under the plugin's name.
Where a trial can put another plugin in its place, the panel gives the location
both serve, `slot.context_program`, and never says which was drawn. The
last row is what the tools' definitions add to each request; open it for each
tool's own size.
**Tool settings** is always shown: whether the turn's commands ran
sandboxed, off by configuration or without the sandbox and why, and, where
recorded, the tools the model was sent, the turn's tool permissions and its
workspace root. It also explains why the turn started without some tools
named in the agent's definition (see [Tools it does not start
with](agents-and-permissions.md#tools-it-does-not-start-with)).
Around them, these sections appear when there is something to show:

- **Changed by plugins** — each change a plugin or saved workflow made to an
  incoming message, the context, a request, a reply, a tool call or its result,
  in the order they were made, with who made it and the parts that differ
  before and after. A refused call shows which hook refused it and any
  reason the hook gave.
  Where variants can stand in for one another, the location is named in place
  of the plugin, and the audit trail says which served. A string longer than
  16,000 characters is cut here and kept whole in the audit trail.
- **Opening** — whether the turn sent what an earlier turn did ahead of the
  conversation, or why it was sent afresh, and what the turn told the model
  had changed: see [What a conversation opens
  with](agents-and-permissions.md#what-a-conversation-opens-with).
- **Effective request** — the selected model and provider, the attempt that
  served the turn and its endpoint, the effort requested and the level and
  control sent (with any note on a clamp), the configured and remaining token
  budget, and, once the turn has ended, what it cost.
- **Provider requests** — each round's request as sent, with where it went
  and how it differed from what was asked.
- **Provider attempts** — each attempt, with its error, endpoint and request.
- **Turn graph** — the revision, the context programme and succession
  implementations and fallbacks, each added step with what fills it and the
  plugin that placed it, and hooks that were available or skipped at setup
  with the plugin that placed each one.
- **Compaction** — each compacted element, the strategy used, the token
  count before and after, how long the pass took where it was recorded, and
  each model call compaction made: its stage, model, token usage, how long
  it took, stop or failure reason, and its request and reply.
- **Omitted from context** — elements the assembly left out, each with its
  reason.
- **Fallbacks** — errors during assembly, and which fallback assembly was
  used.
- **Warnings** — anything else the assembly flagged.

When a compaction record carries strategy `succession-degradation`
(wall-triggered succession), which walls were answered and the turn a
reused diagnosis was written for are held in the report that
`GET /api/turns/{id}/context` returns but are not shown in the panel. The
report retains compaction decisions from the first assembly and the
successor in pass order, even when their names match.

## Recent sessions

The recent-sessions list covers topics and the general scope, newest message
first. It omits memory-curation sessions with no attended session. Each
session is named by the first message a person sent in it. Automated sessions
are grouped by their source conversation, schedule or workflow run, and show
their latest message. A workflow's worker is shown by the name its workflow
gave the work, where it gave one, and says which run it is part of and what
that run was given. A run that no conversation started heads a group of its
own, with what it was given beneath its name. A topic's own list of sessions,
on its settings page, names a worker and its run in the same way.

The list is the **Sessions** place, at the top of the bar on the left; it
stays beside the open session. Narrow it to one topic with the **All topics**
filter, or choose **Show archived** to find sessions hidden after inactivity.
Select an entry to reopen it with its surfaces. Automated sessions are folded
under their source until you open the group, or while one of them is running
or waiting on you. A session whose latest turn ended early says so:
**Stopped**, **Interrupted** or **Last response failed**.

**Copy message** under a message copies its text. **Session actions → Download
transcript…** saves the thread in view, the main one or a branch, as Markdown,
PDF or plain text. It holds the messages Swage has saved, with pictures only
marked, and leaves out reasoning, tool calls and what helpers were asked
unless you add them under **Customise what to include**. **Delete session…**
in the same menu removes the session, and any schedule that continues it.

Sessions nobody has spoken in for seven days leave the recent list. The
delay is set under **Settings → Tools → Session archiving**. A session with
a turn executing stays regardless of age, and an archived conversation still
heads any automated session it started that has not been archived itself. A
new turn on an archived session brings it back, and archiving cancels
nothing and blocks no scheduled continuation.

### Session scratch

Under the data root, general sessions use
`scratch/general/sessions/<session_id>` and topic sessions use
`scratch/topics/<topic>/sessions/<session_id>`. A session in a trusted
active or default workspace can run there while retaining its own scratch
directory.

Deleting a session removes its scratch directory with it, and deleting a topic
removes the scratch directory of each session in it. A folder you attached is
never touched. A scratch directory stays on the disk where something else uses
it: a folder you attached, a place another session was given to work in, or a
place you allowed other sessions to use, whether inside it or holding it. It
also stays where a link has been put in its place, where something is mounted
inside it, or where Swage could not check or remove it. The page then says
that it was kept, where it is and why, and so does the answer an agent gets. A
link inside a directory that is removed is removed as a link, and what it
leads to stays. The folders a session's helpers worked in are those helpers'
own, and stay with them. A helper with no attached folder or assigned working
directory uses its own `delegation-<id>` folder across calls. Deleting the
helper's session removes it on the same terms.

Deleting a topic keeps `topics/<slug>` with its settings, agents and memory.
Swage lists it and any remaining work folders under
`scratch/topics/<slug>/sessions`, including those of schedule scripts,
in `folders_kept`. Creating a topic skips names already in use on disk.
A program polling a turn stopped by either deletion receives `cancelled`
and the reason in `failure_message`, even after the conversation is gone.

The answer to `DELETE /api/conversations/{id}` says whether work was stopped
(`stopped_work`), which scratch directories were removed and kept
(`folders_removed`, `folders_kept` with the reason), and which schedules that
ran in the session were deleted with it (`schedules_deleted`). An agent's change
that nobody was left to [say to
keep](agents-and-permissions.md#changes-that-go-back-unless-you-keep-them), and
that could not be put back, is named in `changes_kept`, a sentence each with
where to change it. The answer to
`DELETE /api/topics/{id}` says the same of the topic's sessions, with how many
there were and which of them, and which workflow runs, were stopped.

## Conversation branching

Any message in a conversation can be branched from, creating a sibling thread
that carries the history up to that message and then diverges. The
conversation's main line is its root thread; its messages are what the
conversation detail returns. A branch's messages are read separately through
the thread endpoint.

Branching and switching happen in the web UI's conversation channel: every
recorded message has a branch action, a thread switcher shows when branches
exist, and the composer sends on whichever thread is active. **Abandon
branch**, beside the thread switcher while you are on a branch that is not
replying, closes it for good: it keeps its history and takes no further turns.
Both branching and abandoning are recorded in the session's audit trail, and a
branch that an agent or another browser makes or abandons shows in a
conversation already open.

Two actions branch and send in one step, while no reply is streaming:

- **Edit message** on one of your requests opens it for editing, with the
  text you originally typed where a hook rewrote it. **Send edited message**
  (or Enter) opens a branch whose history ends just before that request
  and sends the edited text there. **Cancel** (or Escape) keeps you on the
  current thread.
- **Ask again** on a turn's last reply opens a branch the same way and
  sends the turn's request again, so you get a fresh reply beside the old one.

Both send with the composer's current model choice. The original thread
stays as it was and remains in the thread switcher.

The thread switcher lists **Main thread** first, then the branches,
numbered in the order they were created. Each entry shows the opening of
the message the branch was taken from and the date and time the branch was
created, so two branches taken from the same message stay distinct; an
abandoned branch is marked as such. Where the message a branch was taken
from no longer exists, or has no text, the entry shows the branch's number
and creation time alone. Hover over the switcher to read the
active thread's whole label where it is cut short.

A conversation opens on the thread something last happened on: where a
message was last said or a turn last started or ended, or, for a branch
nothing has been said on yet, where the branch was made. That is the main
thread when nothing newer happened on a branch. A branch you abandoned is
never the one a conversation opens on; it stays in the thread switcher,
and a link to it still opens it.

Once a branch is shown, or you choose a thread in the switcher, the page's
address says which thread it is: `?branch=<thread id>` for a branch and
`?branch=main` for the main thread. A reload, a bookmark or a link you copy
then comes back to that thread whatever has happened on another since. An
address with no `?branch=` opens the conversation where something last
happened, except that a link to one of the main thread's messages
(`#message-<n>`) opens the main thread. Choosing the session that is already
open leaves you on the thread you are reading.

This decides only where a conversation is shown. A message sent to a
conversation without naming a thread, through the HTTP API or from a channel
or a schedule, goes to the main thread as before.

## Sending while the agent works

Use **Steer** to correct the agent without stopping its work. You can
send more than one correction. A search or other tool already running can
finish before the model sees your message. If the turn ends before Swage
can pass the message on, it stays in the queue for the next turn.

Claude Code normally reads corrections when its running tools finish.
If a correction reaches Claude Code just as it finishes, Swage waits for
its follow-up answer too. Antigravity can finish writing its first answer
after you send a correction. Swage waits for any permission question to
be answered before passing your message on. Antigravity doesn’t say
whether its model read the message. The conversation shows that Swage
sent it, and Swage won’t send it again, even if you press **Stop**.

Choose **Queue** for a separate job. It waits until this turn ends.
Neither action answers an open question or gives permission. Use the
question's controls to answer it. **Stop** remains available on its own.

Choose **Steer** or **Queue** for **Enter** in **Settings → Messages**.
Swage starts with **Steer**. Press **Alt+Enter** for the other action.
**Shift+Enter** starts a new line.

If the agent needs to stop now, choose **Interrupt and send** or press
**Alt+Shift+Enter**. Swage stops the turn on this thread and sends your
message first. Earlier queued work waits until the new turn ends. An
open question on the stopped turn closes without giving permission.
If that turn has already ended, Swage keeps your message and pictures
for you to send again and leaves any new turn running.

The message box leaves out **Steer** when the current turn cannot take
another message. You can still queue your message or interrupt the turn.
**Steer** needs Antigravity 1.5.0 or later, Claude Code
2.1.248 or later that identifies the opening message in its request, or
a version of Codex that echoes the opening message’s identifier. A turn
where a plugin admits messages at the start cannot be steered.
Changing models, loading a skill with a slash command or sending to
another thread also needs a new turn.

## A message until it is sent

What you type in the message box is yours until you send it or clear it.
Each session keeps its own draft, the text and any pictures attached to it,
and so does the new session that has not started. The draft is still there
when you look at another session or at Settings and come back, when the
page is reloaded, and when the browser or the gateway is restarted. It is
kept in the browser you typed it in and nowhere else: another browser or
device does not show it, and neither does the gateway's record.

Where a branch is abandoned while you are writing on it, by an agent or
from another tab, the message box stays with what you wrote in it. Sending
is off there, since the branch takes no more messages, and the draft goes
with you to the main thread or another branch of the same session.

A browser keeps drafts for one install and one pairing. Pairing a browser
again, or opening another install at the same address, removes what it
kept before showing anything. A private window keeps a draft for as long
as it stays open. The boxes that take a secret, such as a provider's API
key, are never kept.

A message you have sent is kept the same way, pictures included, until the
agent has it:

- **not sent yet** beside a message means it is waiting for the page's
  connection to the gateway. It goes as soon as it can. **Stop** takes
  back messages still being saved in the browser or waiting for that
  connection, whether or not a reply is running. If one is, **Stop** also
  stops the reply. A message that cannot go within twenty seconds comes back
  by itself.
- A message that comes back returns to the message box with the reason
  beneath it. Where you have typed something else since, it is shown by
  the box with **Add to draft**. A message a plugin refuses comes back this
  way, and the conversation says why in the plugin's own words.
- **not sent** beside a message means it was written to a connection that
  was lost (including during a gateway shutdown), or that its turn was
  stopped or failed before Swage had stored it, and Swage has no record of
  it. **Send again** sends the text and pictures. It won’t stop a turn,
  even if you originally chose **Interrupt and send**. **Clear** removes them.
- **delivery uncertain** means another tab did not answer. The browser may
  have paused that tab. Check the conversation before sending the message
  again, as it may already have arrived.
- **held for the next turn** beside a message sent while a reply was running
  means Swage has it. **Stop** leaves it waiting until you send another
  message, which sends it too. **Interrupt and send** runs your new message
  first, then Swage takes the waiting messages in order. A plugin may
  refuse a message at that point.
  The message then comes back to the message box with its pictures, and the
  conversation says why it was refused. If you missed the refusal while away,
  look for **Send again** when the turn finishes, even if another message in
  the queue got a reply.
- Where this happens in a session or branch you have since left, a notice
  says that a message there did not go, and **Open session** or **Open
  branch** takes you to it. The notice names the session as the list of
  sessions does, by the words that opened it. Where the session has no
  messages yet, it gives the opening words of the message instead. Each
  given-back message has its own notice, so dismissing one does not hide
  another.
- Where the session itself has been deleted, in another window or by an
  agent, a message that did not go there and anything you had written in its
  message box move to the message box of a new session, and a notice says so.

The first message of a new session goes to that session, whatever you open
next. If you choose **New session** or another session before the new one has
been made, the message still starts it, and the session appears in the list
of sessions; nothing of it is shown where you have gone. **Stop**, pressed
before the session has been made, keeps the message in the message box. If
the session could not be made, a notice says so, and the message is still in
the message box of the new session that has not started.

After a reload or a lost connection, **checking delivery** means Swage is
looking for your message in the session. This includes a message that was
waiting for a connection when you closed the page. If Swage is unreachable
or still taking the message in, the page keeps it and checks again. Once
Swage confirms that the waiting message never arrived, it comes back to
the message box with its pictures. Nothing is sent again for you.

With Swage open in several tabs, the sending tab follows the message while
it is on its way. Close that tab and another takes over. Once Swage has
queued or refused the message, each tab checks what happened to it, even
while the sending tab stays open. You can send a returned message again
from any tab. It disappears from the others once you do.

Where the browser has no room left to keep anything more, what it kept
before is still shown, and what you write stays on the page until you close
or reload it. If there is too little room to save a message when you try
to send it, the message stays in the box and no turn is stopped. Free some
space and try again. Swage does not send it automatically. If **Clear** or
a move to a new draft fails, the original stays where it was. Free some
space, then use **Clear** or **Retry move**.

A saved picture goes with the message when you send it. You can start a
new draft with other pictures while you wait for a reply. If the browser
never had room to save a picture and you reload the page, you may need to
attach it again.

## Commands and skills

Type `/` at the start of a word anywhere in a message to see the skills
available to the selected agent in this topic; each is used as a command. Type the start of the
name to narrow the list.
Click a suggestion or use the arrow keys and press Enter or Tab to insert
it. Add your request if you have one, then send the message. Escape closes
the list and keeps what you typed. You can use several skills in one message.
For example, “Please use /research for the comparison” loads the research
skill and sends the whole sentence. A name still loads its skill with an
opening `(` or `[` before it, or with a full stop, comma, colon, semicolon,
question mark, exclamation mark or closing `)` or `]` after it; one beside a
quotation mark or an ellipsis character (…) loads nothing. Unknown names,
paths, URLs and examples in inline code or a code block pass through as
ordinary text. A message sent
while a reply is running loads its skills when its own turn starts.

The agent sees skill names and descriptions. When a task fits, it can call
`skill_activate` to read the instructions. A skill loaded by either of you
stays active in that session. The agent can read the skill’s reference files
and run its scripts without asking for separate access to the folder. The
folder is read-only.

In a sandboxed turn, where loading a skill or running one of its scripts
needs review, Swage asks about the skill. Your yes covers that call, or, where
you say it is for the conversation, the topic, the agent or every agent, the
skill and its scripts from then on, also after its files change.
You can forget the answer in Settings. A turn that runs without the
sandbox offers no skill trust: it asks about the call as it would about any
other tool call, and a skill you trusted does not answer it.

Scripts run with the session’s sandbox limits. A script run directly by
its absolute path, with literal arguments, can use the skill’s approval.
A command that adds a pipeline or another command still goes through the
usual shell checks. Loading a skill yourself or letting the agent load it
doesn’t grant permission to run arbitrary commands.

Open the folded line above a reply to see which skills the turn started
with. A skill the agent loaded during the reply appears among its tool calls.
Open the call to read the instructions it returned.

**Settings → Skills** lists the skills of one topic, or of General, with what
each is for, those only one agent has included. Choose the topic on the page.
The switch beside a skill turns it on or off for every topic. A skill switched
off is offered to no agent, has no slash command, and its workflows do not
start. Swage ships three skills. `research`, which gathers sources on a subject
and cites them, and `workflow-authoring`, for writing workflows of your own,
start switched on. `email`, described below, starts switched off. Switch one on
or off there, or ask an agent granted `skill` to.

Workflow Authoring is a guide. Switching it off leaves the
[workflow tools](#gateway-tools) available under the same rules.

### Email

Switch on `email` in **Settings → Skills**. You can ask “What did the
plumber say about Tuesday?” or “Save the attachment in Downloads.”
Asking the agent to send, reply or forward is its go-ahead to send.
Ask for a **draft** if you want to read the message first. Your usual
tool and login permissions still apply.

The skill uses [Himalaya](https://github.com/pimalaya/himalaya), a
command-line mail program. The agent looks for an account in Himalaya 3
that can do what you asked. Otherwise it can set up a separate copy in
`~/.local/share/swage-email` without changing your own settings. Give it
your email address and the name to put on outgoing messages.

For a new account, enter any password the agent requests in the
[login form](#when-an-agent-asks-for-a-login). Himalaya can fetch it by
name through [`swage-login`](#logins-in-programs). If your own settings
already fetch the password with a command, the agent can reuse that
command. Some providers require an app password made in your account
settings. Where a mail program can’t sign in this way, the agent can
open webmail and [hand you the browser](#using-a-website-yourself) to
sign in.

The skill has been tried with test mail servers only. Check the account
and recipients before asking it to send. If a send is interrupted, the
message may have gone even if no copy appears in Sent.

## Image attachments

A message can include images alongside its text. The REST turn-submission
endpoint and the WebSocket send event both accept an `attachments` array, of
entries such as `{"kind": "image_url", "url": "https://example.com/a.png"}`.
`image_url` is the only kind. Its URL is `https://`, or a `data:` URL carrying
the image itself.

The gateway checks three things before any image reaches a model. First, every
image's URL scheme must be one the install accepts: `accepted_schemes` under
`[attachments]` in `config.toml`, `https` and `data` by default. A reference
with any other scheme is refused with a message naming the accepted ones, and
the refusal is recorded in the audit trail. Then it asks whether the model the
turn will run on reads images (see [Models that read
images](#models-that-read-images)), and whether its provider can resolve the
specific URL form the client submitted. A model that reads no images refuses
the turn outright with "the selected model does not read images", so a
text-only model behind a provider that carries images refuses an image at
intake rather than failing the turn at the model call. Where a check of
Swage's own found that the model reads none, the refusal says so, and that you
can set **Reads images** on the model's row in **Settings → Providers** if it
is wrong. A provider that reads images but cannot resolve the reference — for example, a web URL sent to a
Google provider that only accepts inline data or Google File API URIs — is
also refused, with a message advising a base64 `data:` URL instead. `POST
/api/turns` answers a refusal with a 422 validation error and records no turn.
A message sent in a conversation is checked as its turn starts: the turn fails
with the reason, and the message is kept with its images.

Which protocols' adapters carry images, and which URL forms they accept:

| Protocol | Carries images | Accepted references |
|---|---|---|
| Chat Completions (OpenAI) | Yes | Any `https` or `data:` URL |
| OpenRouter | Yes | Any `https` or `data:` URL (same adapter) |
| OpenAI Responses | Yes | Any `https` or `data:` URL |
| Anthropic | Yes | Any `https` or `data:` URL |
| Google | Yes | `data:` URLs (carried inline) and Google File API URIs; ordinary web URLs are refused |
| Antigravity, Claude subscription | Yes | Inline base64 image `data:` URLs only. Antigravity must advertise picture support. |
| Codex | No | — |
| Plugin | No | — |

When an image is present, each adapter converts it to the provider's native
wire format — a typed content array for Chat Completions, an `input_image`
part for OpenAI Responses, an `image` block for Anthropic, and `inlineData`
or `fileData` for Google. Responses and Google also use part arrays for
text-only messages. Stored messages retain their attachments through API
round-trips.

## Reference material

The composer's **Attach files** and **Attach folder** controls give a session
material to work from. A PNG or JPEG image (chosen, or pasted into the message
field) goes with the next message as an [image
attachment](#image-attachments). A text file, and each text file of a chosen
folder, is registered at once as the session's reference material through
`POST /api/materials`, titled by its name or, for a folder, by its path within
the folder. When attaching a folder, the composer skips files with any path
segment starting with a dot. It does not send a folder's images as image
attachments: choose those with **Attach files** instead. It rejects the whole
folder if more than 500 files remain, before checking their size or content.
For an accepted folder it skips empty files, files over 1 MiB and decoded
files containing a NUL character. The list under the message field shows the
session's active material, kept current when an agent or another browser
attaches or removes some, and **Remove** archives one.

Each turn's context carries the active material of its session and of its
topic, General included: one entry per material with its title, type, size and
id. The context quotes materials with a `text/` MIME type whole when they fit
the 4 KiB per-material limit and the space left in the turn's 16 KiB quote
budget. Other materials remain listed by ID. The agent reads material by ID
as the `reference` of `reference_read`, in parts when it exceeds the tool output limit (`[tools]
max_output_bytes`). A turn's context and `reference_read` leave out archived
material and material of another session or topic. Archived material is kept:
`GET /api/sessions/{id}/materials` and an agent granted `conversation` still
list it, with its text, and `POST /api/materials/{id}/restore` puts it back.

## Provider setup

Start the gateway and web UI as shown in the [README](../README.md#quick-start).
The gateway can run before a provider is configured, but cannot answer messages
until you add a provider and model.

In **Settings → Providers**, choose **Add provider** and select the kind that
matches your endpoint:

| Settings kind | Configuration protocol | Use it for |
|---|---|---|
| OpenAI | `openai` | OpenAI's own models |
| OpenAI compatible | `openai` | A proxy, a local server or another service that offers an OpenAI-style API |
| Anthropic | `anthropic` | Anthropic Messages |
| Google | `google` | Google's generative language API |
| OpenRouter | `openrouter` | OpenRouter's Chat Completions endpoint |
| Codex | `codex` | The Codex program installed on the computer Swage runs on, signed in to a ChatGPT account |
| Antigravity | `antigravity` | Google's Antigravity CLI (`agy`) installed on the computer Swage runs on, signed in to a Google account |
| Claude subscription | `claude-subscription` | Claude Code on Swage's computer. For [a gateway, API key or cloud account](#claude-code-on-a-gateway-or-a-key), turn on **Use what the program is set up with**. Otherwise you need a Claude subscription. |
| Plugin adapter | `plugin` | An endpoint an installed plugin translates for; offered once a plugin declares an adapter (see [Model provider adapters](#model-provider-adapters)) |

For **OpenAI compatible**, enter **Provider name** and **Base URL** in the
creation form, then choose **Add this provider** to open its fields.

For an OpenAI-family proxy, set **Base URL** to its API root, including any
prefix such as `/v1`; Swage appends `/responses` or `/chat/completions`. The
**OpenAI** kind uses `https://api.openai.com/v1` unless overridden. You are not
asked which of OpenAI's two APIs to use: Swage [finds out by asking each
model](#what-swage-finds-out-by-asking-a-model). Anthropic and Google base URLs
come before the `/v1/messages` and `/v1beta/models/...` paths their adapters
append; do not copy an OpenAI `/v1` suffix into those routes.

A provider that takes a key opens with **Base URL** above **API key**,
since that says where the key is sent. A **Plugin adapter** provider asks
first for its **Adapter**. For a provider with an address of its own, such as
OpenAI or Anthropic, leave **Base URL** empty unless you go through a proxy.
On a later visit every provider is a closed heading that says what it is, how
many models it offers and whether it has a key; choose a heading to open it. A
link that names a provider, such as the one beside a turn that failed on it,
opens the page on that provider.

**API key** is one control. It says which key the provider uses now and where
that key is kept: stored on this machine for this provider, another saved key,
an environment variable or a file. Paste a key there to store one for the
provider, or to replace the one stored for it; a key kept in the environment
or a file, or one another provider also uses, is left where it is and the
pasted key is stored for this provider in its place, so a key pasted for one
provider never changes the key another sends. A key pasted in the same save as
a new address, protocol or adapter is also stored beside the old one, which
stays among the saved keys until you revoke it. The same goes for a key that a
topic's or an agent's own `config.toml` names: that topic or agent goes on
using the old key until you change its file. The control names the other
providers that use the same key. **Use another saved key** switches to a key
Swage already holds, and **Use no key** leaves the provider without one. A
stored key is never shown again. When the provider refuses the key, the field
says so in place of its stored mark, and a new key goes in the same field.
Swage learns of a refusal as it reads the provider's models: most providers
answer a key they do not know with HTTP 401, Google answers HTTP 400 and says
the key is not valid, and OpenRouter, which lists its models for any key, is
asked about the key itself. A 403 without an explanation when listing
models with a key is inconclusive. Some keys can run models but cannot
list them. Add those models by ID. An address that wants a key where the
provider has none says so beside the models.

### When a server refuses a key

Swage stops sending that key to that server for the rest of the turn.
This includes summaries, delegated work and [workflow
workers](workflow-engine.md#model-fallback), even under another provider
name. Model checks already running on the same account stop asking
further questions. Requests already sent can still finish.

Open **Settings → Providers** and check the address and key. If you
correct a key in a file, save the provider again so Swage reads it.
A new message can try again, even in the same conversation.

### Choosing a model

Codex, Antigravity and Claude subscription run each turn in the installed
program. Leave the address and key to the program. Sign in to Codex on
its row in **Settings → Providers**. Set up Antigravity or Claude Code
on the computer running Swage. [Providers that run an
installed program](#providers-that-run-an-installed-program) says how, and what
each program may do.

For any other kind, give the provider its key. Then choose a model.

1. Paste your key into **API key** and wait for the saved notice and the stored
   credential indicator. For an installed program, sign in instead.
2. Let the provider's model listing load. Swage offers every chat model the
   listing names, so you need not add them one by one. **Refresh models** reads
   it again now. For a model the listing does not name, enter its upstream ID
   beside **Add model**.
3. Choose **Make default** on the row of the model you want, or **Keep as
   default** on the row of the default Swage chose. You can also select a model
   under **Default model**.
4. Wait for the save to be confirmed. New turns use the change without a
   gateway restart.

The key is stored as an encrypted managed secret, with its reference in
`api_key_secret_ref`; no shell export is needed. Some endpoints list their
models without a key, so a listing does not prove your key works. [Models a
provider offers](#models-a-provider-offers) says which models are offered, and
[What a model listing declares](#what-a-model-listing-declares) what Swage
learns about each.

Most settings save when you make a choice, leave a text or number field,
or press Enter. Look for a save button under **Settings → Security**, on
the list of plugins around provider calls and in a plugin's own settings
under **Settings → Plugins**. Use **Save** for the plugin's defaults or
**Save override** for one model. In **Settings → Logins**, the password
store commands save automatically. Each login has its own save button.

A save that changes nothing leaves `config.toml` as it is on disk.
One that changes something writes the file again without its comments and hand
formatting, so keep notes of your own elsewhere. It changes only the settings
you changed, leaving hand edits to other settings in place until restart,
including edits to providers, models and generation presets. If the combined
changes would prevent Swage from loading the file, the save is refused and
tells you what to check.

A save that changes your providers, models or generation presets is refused if
it would break a topic's or an agent's own `config.toml` that loads today, for
example by removing a provider it uses, switching off the model it names as
its default, or choosing a diagnosis model that the file switches off. The
refusal names each such file and setting, so you can correct them first.

**Settings → Security** shows what is running under **In force now**. Where a
rule names a bundle, it lists the tools in that bundle that sessions ask you
about. If `config.toml` holds other checks, because you edited it by hand, the
page lists what each becomes at the next restart, a bundle's changed tools
included, and the controls below show what the file holds. A save that is
refused says so beside the button and changes nothing in force. If something
goes wrong after a save took effect, the page says that it is in force.

For an interactive turn, the selected model's `provider_id` determines its
route. An unreachable or
invalid endpoint produces an error naming that provider and endpoint;
Swage does not silently answer from another configured provider. Setting
`[providers] default` does not redirect a selected model.

### Configure by file

Register a governed secret through the [secret API](#registering-a-file-backed-secret)
first. Copy the returned `reference` into the provider entry and bind a model
to it. For example, the placeholders below describe a GPT-family model; replace
the secret reference and upstream model ID with your own:

```toml
[providers.entries.gpt]
protocol = "openai"
api_key_secret_ref = "secret://file/<returned-id>"
# base_url = "https://api.example.com/v1" # only for a proxy
# api = "responses" # or "chat_completions"; unset, each model is asked

[models]
default = "gpt"

[models.entries.gpt]
provider_id = "gpt"
model_id = "<upstream-model-id>"
```

Use the reference exactly as returned, including its backend and ID.
`models.default` names your catalogue entry; `model_id` is the ID the
provider accepts. A key a model row or its `capabilities` table does not
know, such as a misspelt `offerred`, stops the configuration loading,
naming the key. Restart the gateway after hand-editing `config.toml`.
Complete provider setup before starting the [first session](first-session.md).
Handle any sandbox or tool approvals during its turns.

### Earlier reasoning

A model that reasons before it answers returns that reasoning with its reply,
and many such models work best when it is sent back to them on later requests of
the same conversation. **Earlier reasoning** on the model's row in **Settings →
Providers** controls how far back that goes. Swage omits the control for plugin
providers, and for providers that run their turns in an installed program
(Codex, Antigravity and Claude subscription), because it cannot send earlier
reasoning back through them.

| Choice | `reasoning_replay` | What is sent back |
|---|---|---|
| From listing (…) or Provider default | (unset) | What the provider's model listing declares, which the choice then names; where it declares nothing, **Provider default**: the reasoning on the requests that follow a tool result, and on every later turn |
| Sent back | `every_request` | The reasoning on the requests that follow a tool result, and on every later turn |
| Within a turn only | `tool_rounds` | The reasoning only within the turn that produced it, on the requests that follow its tool results |
| Not sent back | `off` | Nothing |

Choose **Within a turn only** for a provider that wants earlier turns'
reasoning left out, and **Not sent back** for one that rejects requests
carrying reasoning. The setting does not decide whether or how hard a model
reasons; that is its default effort (see
[Effort](agents-and-permissions.md#effort)).

Reasoning goes back only to the model that produced it, on the same
provider entry, in the form that provider returned it. A conversation that
moves to another model sends that model none of the earlier model's
reasoning. Reasoning sent back takes up room in every request that carries
it, and counts towards the context budget and the compaction threshold.

Over OpenAI's Responses API, a provider returns reasoning in a form that can
be sent back only when the request asks for it. With the setting unset, Swage
asks for it only from a model it recognises as one that reasons or one with an
effort set. **Sent back** or **Within a turn only** asks for it from any
model, and **Not sent back** asks for it from none.

For providers that support replay, use the model's
`capabilities.reasoning_replay` in `config.toml`.

```toml
[models.entries.gpt.capabilities]
reasoning_replay = "tool_rounds"
```

A change saved in Settings applies from the next turn of every session on
that model; after hand-editing `config.toml`, restart the gateway. An agent
granted `model_provider` can also read and change it (see
[Configuration in conversation](agents-and-permissions.md#configuration-in-conversation)).

#### Reasoning written in the reply's text

Some servers leave the reasoning in the reply's text, as a block that opens
the reply between `<think>` and `</think>`. From a model spoken to over Chat
Completions, Swage takes such a block out of the reply and keeps it as the
reply's reasoning. Over any other protocol, OpenAI's Responses API included,
the block stays in the text. Where that reasoning is sent back to the model,
it goes back at the head of the reply, as the server sent it; otherwise the
reply goes back without it.

Only a block that opens the reply counts, leading whitespace aside; a later
`<think>` in the text is part of what the model said. A server that gives the
reasoning in a field of its own switches this off, unless some of the block has
already streamed out as reasoning: then the block stays reasoning, and the
field's reasoning is recorded beside it.

### Reasoning a plugin supplies

A plugin's step before the model call can give an assistant message
reasoning it wrote, or that another model call produced (see
[The turn graph](#the-turn-graph)). Two answers about each model decide
what such a plugin can do, and a plugin reads both with `swage.model()`:

- **Accepts supplied reasoning**: whether the model takes reasoning it did
  not produce. Where it does, each adapter sends the reasoning in its
  provider's own form; where it does not, the reasoning is left out and the
  turn's record says why. Supplied reasoning takes room in the turn's
  context budget, and counts towards the compaction threshold, only where
  the model accepts it, so reasoning that will be left out never costs the
  conversation earlier history.

  Reasoning can be supplied wherever a plugin returns messages: a step
  around the model call, a step before or after the context program, or a
  plugin filling the context program itself. Whichever put it there, a
  request to a model that does not take it leaves a
  `supplied_reasoning_left_out` audit event beside the request's
  `completion` event, naming the turn, the completion, the model that served
  the request, the positions of the messages that carried it and why.
- **Drops earlier reasoning**: whether the provider drops reasoning from
  replies before the latest message the person sent, so that a plugin that
  wants the model to keep seeing it supplies it again.

| Protocol | Accepts supplied reasoning | Sent as | Drops earlier reasoning |
|---|---|---|---|
| `openai` | Yes | `reasoning_content` on the assistant message | Yes |
| `anthropic` | No | A `thinking` block with no signature | No |
| `openai-responses` | No | A `reasoning` item with a `reasoning_text` part | Yes |
| `google` | No | A part marked `thought` | Yes |
| `openrouter` | No | `reasoning_content` on the assistant message | Yes |
| `codex`, `antigravity`, `claude-subscription`, `plugin` | No | Not sent; a plugin adapter is handed it only where the model accepts it | Yes |

A model on an `openai` provider that Swage speaks to over the Responses API
takes the `openai-responses` line. These are defaults for the protocol, and
Swage goes by them until it has [asked the
model](#what-swage-finds-out-by-asking-a-model). You can set either answer
yourself on the model's row in **Settings → Providers**: **Supplied
reasoning** (Accepted or Not accepted) and **Reasoning before the last
message** (Dropped or Kept). Each control's first choice names the answer
in force without a setting of your own and where it came from; choosing it
again clears your answer.
In `config.toml` the two are `accepts_supplied_reasoning` and
`drops_earlier_reasoning` under `[models.entries.<model>.capabilities]`. An
agent granted `model_provider` can also read and change both.

### Short replies

A model on OpenAI's Responses API at OpenAI's own address is asked for short
replies (OpenAI's low verbosity) when it is a GPT model from GPT-5 on other
than a chat-tuned one; no other model is. Set `short_replies = true` or
`false` under `[models.entries.<model>.capabilities]` where a model's endpoint
answers otherwise, such as a gateway in front of OpenAI that takes the
preference, or a new model that refuses it. Only the Responses API carries the
preference, so `short_replies = true` is refused when the configuration loads
on a model whose provider speaks another protocol or is set to `api =
"chat_completions"`. It does nothing for a model that Swage found to be spoken
to over Chat Completions.

### Models that read images

Whether a model reads images is one answer per model, and everything that
sends a model an image asks it: the intake check on
[image attachments](#image-attachments), the images a
[tool's result carries](#images-in-tool-results), and `swage.model()` for a
plugin. A model that sets nothing takes its protocol's default, which is
whether the protocol's adapter can carry an image at all:

| Protocol | Reads images by default | Why |
|---|---|---|
| `openai` | Yes | The adapter carries `image_url` parts |
| `openai-responses` | Yes | The adapter carries `input_image` parts |
| `anthropic` | Yes | The adapter carries `image` blocks |
| `google` | Yes | The adapter carries inline data |
| `openrouter` | Yes | The adapter carries `image_url` parts |
| `antigravity`, `claude-subscription` | Yes | The program takes inline pictures |
| `codex`, `plugin` | No | The adapter carries no images |

A model whose provider's listing says whether it reads images takes that
answer before the protocol's (see [What a model listing
declares](#what-a-model-listing-declares)), and where the listing does not
say, Swage [asks the model](#what-swage-finds-out-by-asking-a-model). A
text-only model behind an endpoint that carries images, the common case behind
a Chat Completions server, can also say so on its row in **Settings →
Providers**: **Reads images** (Reads images or Text only). Its first choice
names the answer the row takes without a setting of its own: **From listing**
where the listing declares one, **Found by a check** where asking the model
told, **Not known** where asking it did not (the protocol's default is taken
meanwhile), else **Protocol default**, with what that rests on. The control
appears only for a provider whose adapter carries images: the adapter is the
ceiling, so a model on a `codex` or `plugin` provider reads none whatever
its setting says, and configuration
validation refuses `reads_images = true` for one. In `config.toml` the setting
is `reads_images` under `[models.entries.<model>.capabilities]`, and an agent
granted `model_provider` can read and change it too.

### When a server drops instructions

Some local servers accept a request but show the model only the first system
message. Compare the request in Swage's record with the prompt the server
actually rendered. The same model can have a different chat template on
another server.

For a Chat Completions model, open **Settings → Providers**, open the model,
then **If this model misses some of its instructions**, and choose
**Instruction layout**.

- **Automatic** keeps instructions separate. If the server refuses the
  request, Swage can try one combined system message. It remembers that
  change only after the model gives a usable reply.
- **One system message** combines the instructions in order at the start
  of every request. Choose this if the template silently drops later ones.
- **In a user message** is for a template with no system role. Swage puts
  each instruction in a separate labelled block before the conversation.
  The template sees these blocks as user content, so the model has only
  the wording to distinguish them from the sender's message.

An agent allowed to use `model_provider` can set `instruction_layout` too.
The values in order are `auto`, `single_system` and `in_user_message`.
The same field goes under `[models.entries.<model>.capabilities]` in
`config.toml`. Leaving it out selects **Automatic**.

On the Responses API, a server can refuse to summarise its reasoning.
If it refuses that option before starting the reply, Swage tries again
without the option. Swage remembers successful adjustments for the same
server, account, API and model until the gateway restarts.

### What Swage finds out by asking a model

Some things about a model are in no listing and differ from one provider to
the next. Swage finds them by sending the model a few small requests:

- **Which of OpenAI's two APIs it answers**, Chat Completions or Responses, on
  an `openai` provider. This is asked model by model, before a model is first
  used. OpenAI's own endpoint is asked over Responses first and any other over
  Chat Completions first, and the first to answer is used. A model for which
  you named the [request fields its effort goes
  in](#where-a-request-carries-effort) is asked over Chat Completions first
  wherever it is.
- **Whether it sees reasoning a plugin supplies**, and **whether its provider
  drops reasoning from before your latest message**.
- **Whether it reads images, takes tools, and makes several tool calls in one
  reply**, where its listing does not say. You can set the last yourself, as
  **Multiple tool calls per reply** on the model's row. Over the Responses
  API, Swage still asks for one tool call at a time, whatever the last one
  says.

The rest is asked soon after the first use, or after you switch a model on,
add it, or make it the default or the Light work model. It waits for a moment
when no turn is running, for ten minutes at most. Taking on more than three
models in one change asks about none of them until each is used, so a whole
listing is never asked. A question your own setting or the listing answers is
not asked.

A model's row in **Settings → Providers** says what was found and where each
answer came from. **Check again** asks everything afresh, for example after a
server was upgraded, and says how many requests it sent and why any of
them failed. A failure can be an answer in itself, as from a model that takes
no tools. Your own answer always wins over what a check found.
A check uses the key in force when it starts, even if it waited in a
queue. Answers belong to the server, account and API that supplied them.
Changing the key in a file can change the account even if the filename
stays the same. If a check stops partway through, answers already obtained
can still count for that account. A question Swage knows it never sent
stays open. For example, a plugin can stop a request before it goes out.
That adds nothing to the request count or the model’s failures.

A check never guesses. Where the requests failed, or the replies could not
settle a question, the model's row says **Unknown**, and the setting inside it
**Not known**, with the answer Swage goes by meanwhile. A provider that refuses
the picture it is shown settles that its model reads none only where it says
that it takes no pictures. Any other refusal may be of that one picture, so
whether the model reads images stays **Not known**. A server that reports
no token counts, for one, can leave the reasoning questions open. Questions
whose requests failed are asked again when the model is used half an hour or
more later, or a minute later for which API it answers; the rest wait for
**Check again**.

Every request is in the record as any model call is, with its tokens and,
where the model has prices, its cost, as **Checking model capabilities**.
Through a relay such as OpenRouter, what was found is kept for each upstream
provider that answered, and where several have, the row states only what they
agree on.

To choose the API yourself, open the provider's **More connection options** and
set **OpenAI API**. In `config.toml` this is `api = "responses"` or
`api = "chat_completions"` on an `openai` provider. A provider an earlier release
stored with `protocol = "openai-responses"` goes on using Responses for every
model, as if set by hand.

Nothing is asked of a model that Codex, Antigravity, Claude subscription or a
plugin's adapter serves: Swage sends it no earlier reasoning, and the program or
the plugin settles the rest. Nor is a provider that only a topic's own
`config.toml` describes asked anything but which API it answers.

### What a model listing declares

Most endpoints list the models they serve, and many listings say more than
the model's id: what it reads, how much context it takes, whether it calls
tools, how its reasoning is controlled. Swage reads each entry of a listing
into one set of answers about the model:

- its display name;
- its context window and output limit;
- whether it reads images;
- whether it takes tools, and whether it makes several tool calls in one
  reply;

- its reasoning control: the effort levels it takes, its default level,
  whether reasoning can be switched off, and the request fields the level
  and the switch go in;
- how far its earlier reasoning is sent back;
- whether it reasons at all: a model that does not takes no reasoning a
  plugin's step supplies;
- whether it answers chat: one that does not, such as an embedding or
  speech-recognition model, is not offered on its listing's word alone,
  though a row the owner adds for it stands;
- whether a request at another effort than the one before loses the
  provider's prompt cache.

A listing that says nothing of one of these leaves it unset. Swage
understands these listing formats, and reads every entry in each, the more
specific first; a value one format gives is not replaced by another:

| Format | Where it is found | What it gives |
|---|---|---|
| Swage's own words | `swage` on each entry | Any of the answers above, in the fields and shapes a [plugin adapter](#model-provider-adapters)'s `models` answers with (the `plugin-provider` schema's `DiscoveredModel`, without its `id`): `name`, `context_window`, `output_limit`, `reads_images`, `supports_tools`, `several_tool_calls`, `effort`, `default_effort`, `effort_parameters`, `reasoning_replay`, `reasons`, `answers_chat` and `effort_change_costs_cache`. It is the one format that can say where a request puts the effort level and switch, how far earlier reasoning is sent back, and whether a change of effort costs the cache. Each field is read on its own: one not in its shape is left unset and the rest still count |
| OpenRouter | `architecture`, `top_provider`, `supported_parameters` and `reasoning` on each entry | Images from `architecture.input_modalities`, else from what precedes the `->` of `architecture.modality`; tools from `supported_parameters` naming `tools`, and several tool calls in one reply from its naming `parallel_tool_calls`; context window and output limit from `top_provider.context_length` and `top_provider.max_completion_tokens`; levels and the default level from `reasoning.supported_efforts` and `reasoning.default_effort`, switchable off unless `reasoning.mandatory` is true; a model whose `architecture.output_modalities` (or what follows the `->` of `architecture.modality`) or `input_modalities` names something and not `text` answers no chat |
| A listing that says a model reasons and names no levels | Chutes's `supported_features` or OpenRouter's `supported_parameters` naming `reasoning`, or Phala's `reasoning.default_enabled` | That the model reasons, with a reasoning switch that starts on or off as `default_enabled` says, where it says; a model whose levels or thinking budget Swage documents for its id (an OpenAI reasoning model, say) keeps that control in place of the switch, unless its own row sets an effort control or a request field for the switch is named, and its turns ask for no level unless one is chosen, since the listing named none; where `reasoning.mandatory` is true (said with or without the other signals), no effort control, so no request switches it off. On an `openrouter` provider the switch goes in OpenRouter's own `reasoning.enabled`; on an `openai` one, which documents no such field, it is carried only once a request field for it is named, by the owner or a listing |
| Any OpenAI-compatible server | The entry itself | `name`, the context window from `context_length`, `context_window` or `max_model_len`, and the model's kind from `type` where a server names it (`chat`, `language` or `code` answer chat; `embedding`, `rerank`, `transcribe`, `moderation`, `image` and the like do not) |

Effort levels are read by Swage's names (`minimal`, `low`, `medium`,
`high`, `xhigh`, `max`, with `none` or `off` meaning reasoning can be
switched off); a level Swage has no name for is left out. A blank name in
a list is no name: a list holding only blank names says nothing, and an
empty modality list says nothing either. A listing whose entries name no
model by a string `id` says nothing of which models are present, so no
model is marked missing from it. A declaration
Swage could not honour as written, such as a request field that would
overwrite one the request already carries, is left unset. Media cost tables
are not read. A [plugin adapter](#model-provider-adapters) declares the same
answers for the models its endpoint lists.

llama-swap gives each model's capabilities in OpenRouter's shapes, from the
`capabilities` it is configured with or finds out from the server it runs,
and Swage reads them there. What a llama-swap configuration puts in a
model's `metadata` reaches the listing under `meta.llamaswap` in whatever
keys its author chose, and Swage does not read it: a plugin that knows those
keys can say what they mean, as below.

A plugin says what an endpoint's listed models can do, beyond what these
formats say, with a [provider wrapper](#around-every-provider-call) placed
around the install's provider calls: a model listing read for Settings
passes through it, so its `reply` handler can hold the listing's body until
`end` and hand on the listing with a `swage` object written on each entry,
from whatever the endpoint gives. The `request` handler tells which calls
to follow by their `purpose`, which is `listing` for a listing read. Hold
the body as bytes: a part whose bytes end part-way through a
character arrives as `{ base64 }`, so a listing pieced together from the
`text` of its parts alone can lose some of it. Where an entry already has a
`swage` object, fill only the fields it leaves unset, so that what the
endpoint already says stands.

Each value a model is served with comes from, in order:

1. the model's own setting on its row in **Settings → Providers** or in
   `config.toml`;
2. what the provider's listing declares;
3. for the questions Swage can [ask a
   model](#what-swage-finds-out-by-asking-a-model), what it found;
4. the default for the provider's protocol.

Each control on a model's row offers, as its first choice, the answer the row
takes without a setting of its own, and names its source: **From listing**,
**Found by a check**, **Not known**, or a default. Choosing it again clears
the row's own setting. The `model_provider` tool lists each value beside its
source (`model`, `listing` or `protocol_default`, and for an answer Swage can
find by asking the model, `check` where it found one and `not_known` where it
could not tell; an output limit the model's endpoint stated, lower than the
protocol's figure, is listed as `provider` until the gateway restarts or
rebuilds its provider connections. Saving Settings, updating a stored provider
credential or following a changed listing can rebuild them), `swage.model()`
gives a plugin each answer's `source`, and a turn's record names an output
limit taken from the listing with the source `listing`.

What a listing declares is kept apart from `config.toml`, in
`model-listings.json` beside it, so a gateway that starts without network
access still serves each model with what was last listed. Swage writes that
file; settings of your own belong on the model's row in `config.toml`, under
`capabilities` and on the row itself, where they override it.

### Models a provider offers

The models Swage offers are two things combined:

- **What each provider's listing offers.** Every model a listing names is
  offered, under the key `<provider>/<model>` (for example
  `openrouter/anthropic/claude-sonnet-4`), without anyone adding it. The
  exception is a model the listing says cannot answer chat, such as an
  embedding or speech-recognition model: it is offered only where you have
  added a row for it, or where it is the default. A newly listed model whose
  key is already the name of another model is not offered either.
- **What you decided about a model.** A row under `[models.entries.<key>]`
  in `config.toml` names a provider and a model and holds what you set on
  it: aliases, overrides of what the listing declares, a generation preset,
  a default effort, and whether it is offered. A row takes what its model's
  listing declares, matched by provider and model ID, whatever its key.

A model can have a name of your own. Open a model's row in Settings and fill
in **Name**: the composer, the **Default model** and **Light work model**
choices, an agent's definition and a topic's settings then show that name in
place of the model's key, and the key stays in view on the row and when you
point at the name. The name is the first of the model's `aliases`, so the
model also answers to it wherever a model is named: an agent's definition, a
workflow's `model`, `swage run --model`. A model with no name of yours is
shown by the name its provider's listing gives it, and with neither by its
key. Where two models share a name the composer adds the key to each. The row
shows any other aliases the configuration holds, to be changed or removed;
they stay where they are while you retype the name, and a model whose name you
leave empty is shown by the first of them. A name another model has, as its
key or as one of its aliases, is refused as you type it, with the model that
has it, and is not saved.

Each model's row in Settings opens with a switch, labelled for screen
readers **Offer** and the model's key. A model switched off
(`offered = false` on its row) is offered nowhere a model is chosen: not in
the composer's model menu, not as a default, not to an agent or workflow
that names it. Everything set on it is kept, and switching it on again
brings it back as it was. Switching the default model off makes another
offered model the default; with none offered, the install has no default
until a model is offered again.

**Switch on** and **Switch off** above a provider's models switch them
together: all the provider has, or, with a search typed, the ones the search
found, including rows the page has not drawn yet. They leave alone the models
that something else needs, which the line **Kept on:** names: the Light work
model and any diagnosis model. **Offer only this** on a row switches off every
other model of the provider, found by the search or not, but those kept on; it
then reads **Keep this and required models**.

A model the listing alone supplies is not written to `config.toml` until you
set something on it, make it the default or the Light work model, or name it
as a diagnosis model under `[context]`; switching it off, giving it an alias
or choosing an effort writes its row. A model with a row is yours: it stays
when the listing drops it, marked **Not in the provider's listing**
(`missing_from_listing`), with what was last listed. A model with no row
leaves the catalogue when its listing drops it and comes back when the listing
names it again. A model explicitly named as the default in `config.toml` stays
offered even without a row. An automatic default recorded only in
`model-listings.json` can be replaced. **Remove** on a row deletes what you
set on it. A model the listing still names is then offered from the listing
again. Removing the default model there leaves the choice of default to Swage.

A listing describes the endpoint it was read from. Pointing a provider at
another address, adapter or credential sets its last listing, and what Swage
found by asking its models, aside until the new endpoint's listing is read. A
listing read never offers a switched-off model again or changes what is set on
it.

#### The default model

The default model is yours once you pick one in Settings, the model Swage had
chosen included; Settings says when the default in force is Swage's choice. A
default you chose is written to `config.toml` and stays offered whatever its
listing later says of it: dropped, described as a model that answers no chat,
or not read at all because `model-listings.json` is lost or unreadable. It is
then marked missing from the listing until a listing names it again or you
choose another. A default whose key two providers could have written, such as
`local/sub/alpha` with providers `local` and `local/sub`, would mean whichever
model a listing happened to name, so a start refuses it, naming both, until a
`[models.entries]` row says which provider and model it is; a Light work
model, or a diagnosis model under `[context]`, named that way is refused the
same way. Choosing a default in Settings writes that row. A default already
present in an older `config.toml` is read as an explicit choice because the
file does not record who picked it.

Swage chooses the first offered key in sort order when no default has been
chosen. It keeps its automatic choice while that model is offered. If the same
model is offered under a different key on the same provider, that key takes
over. Otherwise Swage chooses the first offered key again. Swage checks the
choice at startup and when the listing drops the model or the model is
switched off. A listing update or Settings save records the choice in
`model-listings.json`, including a choice first made at startup. At startup
the gateway logs the default and whether `config.toml` set it. A save made
while Swage's default is in force does not take Swage's choice for yours.
Swage's choice never sets the default provider, which only you set.

A save is judged on what it changes. A diagnosis model under `[context]`
that a listing has since dropped, or that you wrote there by hand and have
not restarted into, refuses no save that leaves it alone; naming a model
the catalogue does not offer, or switching off a model a diagnosis setting
names, is refused, naming the setting.

A conversation keeps the model it was started on, or the one last chosen for
it. When that model leaves the catalogue, because its listing drops it or you
switch it off, the composer says so and asks for another model, and a message
sent to the conversation without one is refused rather than sent to the
default model. A helper's own conversation goes on with the model the helper
was started on, which its **Model** menu shows as **Current**, until you
choose another there. An agent whose definition chooses a model the catalogue
no longer offers is refused the same way, in conversations that have no model
of their own and when it is delegated to. Where a topic's or an agent's
configuration switches off every model it has, a message is refused, saying
every model the conversation could run on is switched off.

A conversation carried over from release 0.0.2 or 0.0.3 keeps the model it
had chosen there, under that model's key. Where the name it had chosen
fitted no single model, the conversation asks for a model, naming its
earlier choice, and runs nothing until you choose one.

#### The Light work model

**Settings → Providers** offers a second choice under the default: the
**Light work model**, a cheaper or faster model for work that needs no strong
one. In `config.toml` it is `light` under `[models]`, by the model's key, and
a topic's or an agent's own file can name another. These run on it:

- an agent whose definition is marked for light work, when another agent
  delegates to it or a workflow runs it (see [Creating and editing
  definitions](agents-and-permissions.md#creating-and-editing-definitions));
- a task that the delegating agent marks light in its `delegate` call;
- a workflow's [wake gate](workflow-engine.md#wake-gate-evaluation) that
  names no model;
- a workflow's model role marked `lightWork`, where neither the run nor the
  role's `defaultModel` names a model for it (see [Choosing worker
  models](workflow-engine.md#choosing-worker-models)).

A model named for the work itself wins over the mark: by the task, by the
agent's definition or its own `config.toml`, or by the workflow's call. With
no Light work model chosen, light work runs where it would without the mark:
on the model of the conversation that set it going, or on the topic's default
for work no conversation started. A switched-off model cannot be chosen, and
the chosen one cannot be switched off. Removing it from the provider's models
leaves none chosen.

#### When the listing is read again

Swage follows each listing as it changes. It reads a provider's listing
again:

- when a saved provider's section is opened in Settings, and on **Refresh
  models**; a section left closed is not asked;
- when an agent asks for a provider's models with the `settings` tool;
- when a script calls `POST /api/settings/providers/{id}/models/refresh`,
  which answers with the models, or with the reason: 502 where the provider
  could not be read, 500 or 503 where Codex, Antigravity or Claude Code could
  not be started or asked, and 422 where its key could not be read on Swage's
  own machine;
- when the gateway starts, in the background, and every hour after that,
  for every provider but those that run their turns in an
  installed program (Codex, Antigravity and Claude subscription).

A closed provider’s heading shows **Key unavailable** if Swage could
not read the key, **Cannot connect** if it could not reach the server,
or **Key refused** (**Key needed** if none was supplied). Open the
provider to see what happened.

Swage remembers replies for each server and key until the gateway
restarts. Two providers using the same account share that history.
If a missing file returns with the same key, an earlier refusal can
reappear. A different key has its own history.

Some servers list models for anyone. If the server refused a key for a
message, a successful listing leaves the refusal in place. An answered
message clears it. Until a key has worked for a message, a server that
forbids a message without explaining why counts as refusing the key.
See [When a server refuses a key](#when-a-server-refuses-a-key).

A Google provider reads the Gemini API's listing (`GET /v1beta/models`) and
offers the models that serve `generateContent`, with their display name and
input and output token limits. An Anthropic provider's listing says how each
model reasons: the effort levels it takes and whether reasoning can be
switched off. It also gives the model's name and whether it reads images.

A listing that names a new model, or declares something new about one, changes
the saved listing and nothing you set: what you set stays as it is, and goes
on overriding it. It writes `model-listings.json` alone and leaves
`config.toml` as it is on disk, edits you made by hand and have not yet
restarted into included. Listings are followed in the order they were asked
for: one answered after a later read of the same provider has been followed is
dropped. A save that changes both files writes `config.toml` first. If writing
is interrupted, the configuration on disk still has any listing it can use.

Each change is written to the audit trail as a change to the provider's
configuration, with the provider's models before and after. It is recorded
under `model_listing`, or, where an agent asked for the models, under
`settings` with the agent's session.

A listing that cannot be read changes nothing, and its models keep what was
last listed. Settings or the agent is given the error; for a read at start or
on the hour, the gateway logs a warning.

### Models that take no tools

A model takes tools unless its own setting or its provider's listing says
otherwise. A turn on a model that takes none runs with no tools offered,
whatever tools its agent has: the request carries no tool definitions, and
the turn's record notes that tools were withheld, with where that answer
comes from and why. Set it on the model's row with **Takes tools** (Takes
tools or No tools), as `supports_tools` under
`[models.entries.<model>.capabilities]`, or through `model_provider`.
`swage.model()` gives a plugin the same answer as `supports_tools`.

### Where a request carries effort

A model's effort control takes a level from its levels, and can be switched
off where the model allows it. What follows is for models spoken to over Chat
Completions, on an `openai` or `openrouter` provider; over any other protocol,
OpenAI's Responses API included, the fields named here are not used. A Chat
Completions request carries the level in `reasoning_effort` and switches
reasoning off by sending `none` there. A model whose server takes its
reasoning control elsewhere, as open models served through their chat template
often do, names its own request fields:

- the field its level goes in;
- a field that switches its reasoning on or off, sent `true` with any level
  and `false` for `off`, which then sends no level;
- with no switch field, the word its level field takes for `off`
  (`off_level`), where that is not `none`. A listing sets it only in
  Swage's own words, under `swage`, so the word stays `none` unless you or
  such a listing set it.

Each field sits at the top level of the request body or inside its
`chat_template_kwargs` object. A model whose reasoning can only be switched on
or off has a switch-only control (`control = "switch"`): every level but `off`
switches it on at the model's own depth, and `off` switches it off. Its turns
record the control as switched on, noting that no level was sent. On an
`openrouter` provider a switch whose model names no field of its own is
switched on through OpenRouter's `reasoning.enabled`, and switched off as a
level, with `none` in `reasoning_effort`. Since a switched-on model serves
none of the named levels, Settings offers its default effort as **Off** or
**On** (On is saved as `medium`, and a level saved earlier is kept and shown
as On), `model_list` gives it `effort_switches_reasoning: true` beside
`effort_levels: ["off"]` and `model_provider` gives it
`effort_switches_reasoning: true`, a workflow call's attempt records no level
for it, and a call that sets an effort other than `off` is refused by any
`minEffort` above `off`. A listing's default for a switch is kept, and
`model_provider` lists a default effort as a turn starting on the model is
served it: a level the model lacks as its clamp, and null beside its source
where no request carries it.

A listing can also describe a model whose reasoning can be switched off and
nothing more. Settings calls this **Off only**.

The control usually comes from the provider's listing. To correct it, open the
model's row in **Settings → Providers**, choose **Change supported effort**,
pick a **Reasoning control** and choose **Apply effort control**; **Use
detected effort control** goes back to the listing's. The request fields are
set in `config.toml` alone:

```toml
[models.entries.local.capabilities.effort]
control = "levels"
levels = ["low", "medium", "high"]
can_disable = true

[models.entries.local.capabilities.effort_parameters]
level = { key = "reasoning_strength", placement = "chat_template_kwargs" }
switch = { key = "enable_thinking", placement = "chat_template_kwargs" }
```

`placement` is `body` or `chat_template_kwargs`. Configuration validation
refuses effort fields on any other protocol or on an `openai` provider set to
`api = "responses"`, a field that would overwrite one the request already
carries, and, on an `openai` provider, a switch-only control whose own fields
name no switch. A switch-only control that names no fields of its own takes
its switch field from the provider's listing; on an `openai` provider it is
served no effort control while no listing names one. A turn's effort record
names, under `parameters`, the fields the model names for its effort; which of
them a request writes follows from the control the record gives (a
switched-off model with a switch field is sent only the switch, for instance),
and a level the model names no field for goes in `reasoning_effort`.

## Providers that run an installed program

[Codex](#codex), and [Antigravity and Claude
subscription](#antigravity-and-claude-subscription), take no address and no key.
Each turn runs in a program installed on Swage's computer, on the account signed
in to that program. This section says how to sign in, what each program may do,
[what their turns have in common](#turns-in-an-installed-program) and what they
cannot do.

### Codex

A Codex provider (`protocol = "codex"`) works on a ChatGPT sign-in. Install
the Codex program, add the provider in **Settings → Providers**, and sign in
there with **Sign in with browser**, or with **Use device code**, which gives
you a code to enter on the page it opens. The program's models are then
listed: choose **Make default** on the one you want. **Check now** asks again
whether it is signed in, and **Sign out** ends the sign-in.

Codex runs the model and its own commands and file edits; Swage supplies the
conversation and the session's tools. The session's permissions cover both:

- Codex works inside its own sandbox, which reaches what the session's own
  commands may reach: it writes in the workspace, but not in a folder you
  attached for reading only, and does not see the private files Swage hides
  from commands. It sees less than they do in one way: a file or folder they
  may only read inside a hidden place, such as `~/.ssh/config` or the files of
  the skills Swage ships, is hidden from Codex's own commands. It can read one
  with the session's `shell` tool, which it is offered beside its own.
- Codex's commands get the same few of Swage's environment variables as the
  session's sandboxed commands, those you list in
  `sandbox.environment_passthrough` included. With the session sandbox off,
  including under **No limits**, Codex's commands can use the network.
- Codex can request a folder for one command or for the rest of the turn.
  If some paths inside it must stay closed, Swage refuses the one-command
  request without asking you. Codex can only accept a yes or no for a
  command. For the turn, Swage can also tell it which paths to leave alone.
  For example, if you allow writes to your home folder for the turn, Codex
  can write files directly in it and use normally writable hidden folders
  such as `~/.config`. This alone gives no write access to Documents
  and does not reveal hidden keys in `~/.ssh`.
- When Codex asks to run a command outside its sandbox or with the network,
  permission to leave is separate from permission to use `shell`. If the
  run already has permission to run outside the sandbox, or skips
  questions, it can proceed without a separate question. A review of the
  command itself may still be required.
- A private folder stays closed to Codex's own commands until its next turn,
  even once you have allowed it. The session's `shell` can use it at once.
- Codex's commands need the `shell` tool, its edits to existing files
  `file_edit`, and its creating, deleting or moving a file `file_write`. Each
  is granted for itself. Without `shell`, Codex has no commands. With `shell`
  but not both of the others, a file change is made only where its own tool is
  granted, and the sandbox is read-only unless each command is checked with
  you first (see the next point), so a command that has to write names the
  folder it writes in. Codex makes a change to several files whole or not at
  all, so one that edits a file and also creates, deletes or moves one needs
  both tools, and may raise a card for each.
- With `shell`, `file_write` or `file_edit` on the session's
  `require_approval` list, every command and file change Codex wants to make
  is checked against the list first, and one that needs a review raises a
  card. A session that asks nothing raises no card for any of these.
- An answer you chose to have remembered covers later requests, and Codex's
  requests are put to you one at a time.
- A plugin or hook that checks the session's tool calls also checks what
  Codex asks to do, and one that would change a request declines it. It does
  not see the commands and edits Codex makes inside its sandbox without
  asking.
- A change outside the workspace can go ahead if the sandbox already
  allows writing there, for example in a shared cache. Otherwise Swage
  checks the folder as it would for a command that names it. Swage refuses
  writes in a folder attached for reading only without asking. It also
  refuses requests for network access or full access for the rest of the turn.
- A single file you allowed to be written, rather than its folder, can only be
  read by Codex's commands, or is hidden from them where it lies inside a
  hidden place. Codex asks before it changes one.
- When Swage recognises a sandbox refusal or refuses a request, Codex is
  told what was missing and what is open, and the turn's record says so.
- In a session that asks before changes, Codex asks you about each command and
  each file change. Its commands can write nowhere until they name a folder.
- A turn with nobody to ask, such as a scheduled one, runs commands and edits
  inside Codex's sandbox as its grants allow. A request to run a command
  outside that sandbox is declined unless the session runs with
  **No limits**, its questions are skipped, or its sandbox is turned off.
- Codex's own web search, and the apps and plugins of its account, are
  switched off. It searches with the session's `web_search` where that is
  granted.
- In a session on a paired remote device, Codex runs no commands and changes
  no files itself, because it could only do so on the computer Swage runs on.
  The session's tools work on the device as usual.

When a turn ends or you stop it, Swage has Codex stop the commands and agents
it still has running for the turn, all at once, and withdraws a question one of
those agents had put to you. A command that Codex does not say it stopped, as
when Swage itself is shut down, is shown with **Call completion unconfirmed**,
since it may still be running. If you take
away access that Codex's commands could use while it is working, its turn is
stopped, and the next one works within the access that is left. Access you add
is Codex's as soon as it names the folder, and without naming it from its next
turn. A file change it asks to make is checked against the grants as they stand
at that moment, so one in a folder you have just added goes ahead. If Swage
says the installed Codex did not take the session's permissions, update Codex.

The provider's row says what Codex's turns are billed to: your ChatGPT plan,
or an API key or cloud account where Codex is signed in with one of those.
Codex works on its own sign-in, unless Swage is started with an access token in
the environment variable `CODEX_ACCESS_TOKEN`, which Codex uses in its place.
An OpenAI key in that environment is not used for its turns, whether or not
Codex is signed in.

Swage runs one Codex, on one sign-in. A second Codex provider that names
another program or sign-in folder in the configuration file is refused. When
you change the program or the folder, the next turn starts the one you named,
and a turn already running, or a sign-in you are in the middle of, finishes on
the one it began with.

A Codex model serves conversations only, and is sent text only: an image
attached to a message is refused. Work that asks a model for one completion,
and an agent a conversation delegates to, is refused on it, so give those a
model on another provider.

Codex models can also be reached with an API key through an **OpenAI** or
**OpenAI compatible** provider: choose **Make default** on the model's row
there. A Codex sign-in supplies no credential for these routes.

### Antigravity and Claude subscription

Both use the account signed in to the installed program.

| Kind | Protocol | Program | Sign in with |
|---|---|---|---|
| Antigravity | `antigravity` | `agy` | `agy login` |
| Claude subscription | `claude-subscription` | Claude Code (`claude`) | `claude auth login` |

Install the program on Swage's computer, sign in to it in a terminal there, as
the user Swage runs as, then add the provider in **Settings → Providers**. Its
heading says whether the program is signed in, and **Check now** inside asks
again. Open it to see the models the program offers. Swage reads them when you
open the section, check the sign-in or choose **Refresh models**. It asks the
program where the sign-in stands and which models it offers, and never reads,
keeps or passes on the sign-in it keeps. To sign out, use the program.

Swage looks for each of the three programs, Codex too, on its own path. To use
one kept elsewhere, give its full path as `command` under
`[providers.entries.<id>]` in `config.toml`.

Both programs can also work on an API key, a cloud account or a gateway, and
bill you there. Swage therefore asks the program what it is signed in with
before each turn. By default it requires a Claude subscription for Claude
Code or a Google sign-in for Antigravity. Otherwise the turn fails, saying what the
program would have used, and the provider's row says **Not on a
subscription**. A check that fails gives no turn to the program either. For
Claude Code you can choose otherwise: see
[Claude Code on a gateway or a key](#claude-code-on-a-gateway-or-a-key).
Variables you list in `sandbox.environment_passthrough` are
not given to either program, nor to the commands Antigravity runs itself, so a
key listed there for your agents' commands is never used for a turn.
Antigravity does not say what a Google sign-in is billed to, so its row cannot
either: if you chose to pay by use through a Google Cloud project when you
signed in, its turns are billed to that project, and not to a plan.

Swage starts the program for each turn and serves it the session's tools
while the turn runs.

- Claude Code has no tools but the session's. Its commands, edits and reads
  are the session's own tool calls, with the same permissions, approval cards
  and sandbox as on any other model. Swage gives it the session's
  instructions, and it reads none of your own Claude Code settings, memory or
  `CLAUDE.md` files.
  Where you turned on **Use what the program is set up with**, it is also
  given [the part of your settings that connects
  it](#claude-code-on-a-gateway-or-a-key).
- Antigravity keeps tools of its own for commands and files beside the
  session's, and asks before using one. A command is checked as `shell`, a
  read as `file_read`, a new or rewritten file as `file_write` and a change to
  one as `file_edit`: what the session's permissions allow goes ahead, what
  they ask about raises an approval card, and the rest is declined. A file
  change can go ahead outside the workspace if the sandbox already allows
  writing there.
  A command that asks to leave Antigravity's sandbox, or that its sandbox
  would let reach further than the session may, needs permission to run
  unconfined. If the run already has that permission or skips questions,
  you may see no question at all. The command still needs `shell` and
  any review the session requires for the call.
  A file in a folder attached for reading only is declined without asking, and
  so is anything no tool of the session does, such as Antigravity's own web
  access. In a session whose commands run on another device, all of
  Antigravity's own actions are declined and it works through the session's
  tools. The one exception, in any session, is the program's own files on
  Swage's computer: its notes on the conversation, and the descriptions it
  keeps of the session's tools.
- Swage tells Antigravity's sandbox which folders its commands may change, and
  no more than that. Whether those commands can read your private files or use
  the network is up to Antigravity, not to Swage, and the conversation's
  **Permissions** menu says so when you point at it. Without a way to name one
  more folder, its own commands cannot be given one; the session's `shell`
  can.
- Antigravity loads the skills, rules and tool servers you have set up for it,
  as it does in a terminal. Its calls to those servers are declined.

Like a Codex model, a model on either provider serves conversations only. To
use a Google or Claude model with an API key, add it to a `google` or
`anthropic` provider, where Swage runs the turn itself.

### Claude Code on a gateway or a key

If your Claude Code goes through a gateway, or works on an API key or a cloud
account, open its provider in Settings → Providers and turn on **Use what the
program is set up with**. This lets Claude Code use its own setup when it
reports a different way of paying. The provider's row and the turn's
record then name what Claude Code reports. A first-party claude.ai sign-in
still appears as a subscription. Claude Code does not say which address
a gateway's token is sent to. With the switch off, only a Claude
subscription can run a turn.

An agent with `settings` can change this switch. Swage normally asks first.
Under **No limits** or with questions skipped the agent can change what
you pay for without asking, unless you require approval for each change.

Swage starts Claude Code itself, without your shell. It therefore finds an
address or key kept in Claude Code's own user settings
(`~/.claude/settings.json`), and does not find one that a shell alias, function
or profile sets. For those, write a script that sets them and starts Claude
Code, make it executable, and enter its full path under **Command** in the same
place:

```sh
#!/bin/sh
export ANTHROPIC_BASE_URL="https://gateway.example"
export ANTHROPIC_AUTH_TOKEN="$(cat "$HOME/.config/gateway-token")"
exec claude "$@"
```

The `"$@"` passes on what Swage asks of Claude Code, so the script does not
work without it.

If you keep Claude Code's files in a folder of your own choosing, start Swage
with `CLAUDE_CONFIG_DIR` set to that folder. Claude Code then finds its sign-in
there, and Swage your settings.

Swage reads that `settings.json` each time it starts Claude Code and hands over
part of it, in a file only you can read. The file is deleted when Claude Code
ends, or when Swage next starts if Swage was cut off before that. What is handed
over is:

- the variables under `env`, whatever they are for, except those of Claude
  Code's own that would change how it works in a session. The ones that connect
  it or say what its model takes are among those handed over;
- `apiKeyHelper`, `awsAuthRefresh`, `awsCredentialExport` and
  `gcpAuthRefresh`, the commands that sign it in. Claude Code runs them on the
  computer Swage runs on, as you;
- `availableModels`, `modelOverrides` and `modelPicker`.

Your output style, language, plugins, agents, hooks, status line and
everything else in the file stay out of Swage's turns, which have the
session's instructions and tools and no others. Claude Code takes
`customHeadersHelper` from your own file and from nowhere else, so a gateway
that needs it cannot be used in Swage.

If your gateway repeats a key in an error, Swage masks it in the conversation,
in the turn's record and in Settings wherever it can tell the key from your
settings: a variable, header, cookie or part of an address whose name says that
it is a key, token or password, a password in an address, and anything that
looks like a key, whatever its name. It cannot know:

- a key that `apiKeyHelper` or another such command prints;
- a key that your script sets, as the one above does;
- a short key under a name that does not say it is one;
- a key of fewer than eight characters that is a plain word or a number, and
  any key of fewer than four.

To go back to your subscription, turn the setting off. If you had entered a
script under **Command** that sets an address or key, empty that field as well,
since Swage starts what it names whether the setting is on or off.

### Turns in an installed program

Turns in Codex, Antigravity and Claude Code are one kind of turn. Swage hands
the program the conversation and the session's instructions, the program's own
agent works from there, and its reply becomes the turn's reply.

- You can change the model in the middle of a conversation. The next turn is
  answered by the model you chose.
- Later turns go on in the conversation the program keeps, as long as the
  program finished the turn before, the provider, its command and the
  session's folders are the same, and the conversation has not [opened
  afresh](agents-and-permissions.md#what-a-conversation-opens-with). A change
  of model or of the tools, as when a new version of Swage brings some, opens
  it afresh too, but there the program still goes on. If it was told of an
  earlier change to its instructions and they have changed again since, your
  message tells it so. Codex
  also starts a new one when the session's tools or permissions
  change and after Swage restarts. A program
  with no conversation to go on with is handed the whole of yours, with the
  tools that were called and what they returned, as Antigravity and Claude
  Code are at every turn of a session on a paired remote device.
- What Codex and Antigravity do themselves, such as running a command or
  changing a file, shows in the conversation beside the session's own tool
  calls, with its result. So does what the agents Codex starts do. A command
  still running when the turn ends is stopped with it and shows as cancelled,
  or as unconfirmed where Codex does not say that it stopped.
- The turn inspector shows the request the program was handed, what became of
  it and the model that answered.
- A turn's tokens are those of every model call the program made for its reply,
  whether the turn finished, failed or was stopped. Where the program left out what one of
  them took, no total is shown, since it would be short.

What an installed program cannot do:

- Codex is given no images. A message with one attached is refused, and a
  tool's result reaches it as text. Antigravity and Claude Code take the
  images you attach and those a tool returns.
- A step you have placed before the model call runs once in a turn, over the
  conversation the program is handed, because the program makes its later
  model calls itself. If the step changes earlier messages, the program starts
  a new conversation of its own for that turn and the next.
- A step placed after the model call sees the finished reply. The program's own
  conversation keeps the model's words as they were.
- The limit on a call that keeps failing the same way counts calls of the
  session's tools, and not what the program does itself.
- The tokens of a Codex model call you stop partway are not counted, since
  Codex reports a call only when it ends. Those taken by agents Codex starts
  are left out of the turn's tokens, and are in its cost.

## Provider credentials

A provider entry has two credential fields, checked in order:

1. **`api_key_secret_ref`** — a `secret://` reference resolved through the
   gateway's secret manager. Successful access is audited; active secret
   values redact captured provider requests and provider-attempt errors.
   This is the governed path.
2. **`api_key_env`** — a direct environment-variable read (`std::env::var`)
   when the provider runtime is built. This is the legacy path; the gateway
   logs a warning when it is used. It bypasses secret-access auditing and
   redaction based on active secret values. Pattern-based safety filtering
   of tool results still applies.

When both are set, `api_key_secret_ref` wins. A provider whose key cannot
be read — a secret revoked or missing, a file or variable absent — refuses
every request with that reason and sends nothing.

A running provider holds the key it was built with. Rotating, revoking or
restoring a secret through Swage builds the providers that send it again
before the change is confirmed, and a turn already under way uses the new key
from its next model call; a call already sent finishes with the key it was
sent with. Where the address the turn is calling is no longer one you have
saved with that key, its next call is refused instead, so that a new key never
goes to an old address: "The provider address or key has changed. Save the
provider and try again." A change Swage does not see, such as a secret's file
edited in place, reaches the running providers at the hourly listing read (see
[When the listing is read again](#when-the-listing-is-read-again)), the next
settings save, or a restart, whichever comes first.

A credential travels in plaintext when the provider's `base_url` is
`http://` and names an address other than this machine's loopback: anyone
on the path can read it. A local model server on `localhost` or `127.0.0.1`
is never plaintext in this sense, and needs no setting. For a remote
`http://` endpoint, **Plaintext credentials** in the provider's form under
**Settings → Providers** sets `plaintext_credentials`. The policy applies
when the provider is built and when model discovery sends a credential.

- `warn` (the default) — requests are sent, after one warning for the
  provider in the audit record (event kind `provider_credential_exposure`).
  A rebuild of the same provider finds the warning and adds none. If the
  audit record cannot be written, the gateway logs the warning and still
  sends the request.
- `refuse` — nothing is sent: every request fails with the reason, and the
  refusal is recorded once.
- `allow` — requests are sent and nothing is recorded.

A provider with no credential is never judged. A credential is a key the
provider is configured with, or one its `base_url` carries: a user name or
password, a query value of eight bytes or more, or a path segment holding a
run of twenty or more letters and digits, at least one of each, with no
separator, as a generated key is written. (Which parts of an address are
masked where it is recorded or shown to a wrapper is a separate, broader
rule.) A
route named for a deployment or a model, such as `deployments/gpt-4o-mini`,
carries none. The voice provider follows
the setting of the provider that serves voice.

### Secret manager and backends

Once Swage has read a secret it masks the value in its records, pages and
API replies, including a reply still being written. A [password store of
your own](#your-own-password-store) can delay that first read. Masking
doesn't cover every log. Two exceptions matter when sharing output.

- A value shorter than four characters, which turns up by chance all through
  ordinary text.
- What **Settings**, the secret API and the recovery API answer. Those hand
  over the configuration and stored secrets themselves, so a key you wrote
  into a provider's address, for instance, shows there. Treat a recovery
  export as you would a password.

Once a program or tool has received a password or key long enough to mask,
Swage keeps it hidden until the gateway restarts, even after you revoke,
replace or remove it. [One-time codes](#logins-in-programs) have a shorter
masking period.

In **Settings → Logins**, look under **Stored secrets that need attention**
for values Swage couldn't read or that are too short to hide. You can
revoke a secret there or replace a value Swage keeps itself.

Four backends determine where a secret's value lives:

- **Managed** — encrypted at rest in the gateway's own SQLite store. Swage
  uses this for generated values unless it saves a login in your own
  password store.
- **Environment** — the secret names an environment variable of the gateway's,
  read each time it is used. Register one with `"backend_kind": "env"` and the
  variable's name as `external_reference`.
- **File** — the secret names a file on the gateway host, re-read on every
  access, so a provider built again after the file changes reads the new
  value (see above for when that happens). A JSON pointer
  (RFC 6901) can optionally select a single field from a JSON file rather
  than using the whole file's content.
- **Command** — the secret names a command line, which the gateway runs on
  its host each time the secret is used and which prints the value. The
  command finds the entry's id in `SWAGE_LOGIN_ID` and its name in
  `SWAGE_LOGIN_NAME`.

For managed secrets, startup normally keeps the encryption key in
`secrets/managed-secret.key` under your data root; `SWAGE_MANAGED_SECRET_KEY`
can supply it instead. Keep the encryption key with the database in backups.
Losing or changing the key makes stored credentials unreadable; do not put
its contents in logs or documentation.

### Registering a file-backed secret

Create the secret through the API (`POST /api/secrets`), specifying the file
path, the JSON pointer if the file is a JSON document, and
`"provider_key"` as the material kind:

```json
{
  "name": "my-provider-key",
  "material_kind": "provider_key",
  "owner_kind": "operator",
  "backend_kind": "file",
  "scope_kind": "provider",
  "scope_id": "my-provider",
  "external_reference": "/path/to/provider-key.json",
  "metadata": { "json_pointer": "/api_key" }
}
```

The JSON file must contain your provider API key in its `api_key` field.

The response includes a `reference` field (`secret://file/<returned-id>`).
Point the provider entry's `api_key_secret_ref` at it to bring the credential
under the governed path:

```toml
[providers.entries.my-provider]
protocol = "openai"
api_key_secret_ref = "secret://file/<returned-id>"
```

### Registering a managed secret

For a key that is not already in a file, **Settings → Providers** stores it as
a managed secret, named after its provider (“Anthropic API key”) with a line
saying what it is. Its scope is `global`: Settings offers it to your other
providers too, and you can grant it to a plugin, but it is never typed on a
website. An API client can also send `POST /api/secrets` with the key inline
in the JSON body:

```json
{
  "name": "my-provider-key",
  "material_kind": "provider_key",
  "owner_kind": "operator",
  "backend_kind": "managed",
  "scope_kind": "provider",
  "scope_id": "my-provider",
  "value": "<provider-api-key>"
}
```

Replace the placeholder with the key. Use the returned `reference` verbatim in
`api_key_secret_ref`. The `provider` scope keeps a key from plugins and
websites, and Settings offers it for the provider `scope_id` names alone. It
does not stop another entry in `config.toml` from naming the same reference:
every provider entry that names a key sends it. The create response includes
the submitted value in `revealed_value`; keep the response out of logs and
reports. `owner_kind` is a label of your own, except `agent`, which marks a
secret an agent stored and is refused here.

`POST /api/secrets/{id}/rotate` requires a non-empty `value` of the right
kind for a managed secret or a login with `in_own_store: true`. For the latter,
leave out `external_reference`. A login saved with different password store
commands can be replaced once all three original commands are back. For a
secret registered directly with an environment variable, file or command,
change `external_reference` or `metadata` instead. These refuse a `value`.

`POST /api/secrets/{id}/revoke` stops a secret being used and `POST
/api/secrets/{id}/restore` lets it be used again.

`PUT /api/secrets/{id}/details` replaces the name and details. With the
login's `updated_at` in the `X-Swage-Secret-Version` header, the change is
refused if the login has changed since that reading. On `POST /api/secrets`,
the `X-Swage-Separate-Login: 1` header refuses an addition that would
answer a waiting request.
`DELETE /api/secrets/{id}` removes the secret from Swage. `value_left_in`
names the environment variable, file or command that still supplies it, or
where to check if your password store did not confirm removal.

### Logins

A login is a stored secret you sign in to something else with: a password, a
token or API key, an SSH key, or the setup key of an app's one-time codes.
**Settings → Logins** lists every one, with what it is for, which agents may
use it, how long it is kept and when it was last used. Below them it lists
what Swage signs in with itself, such as a provider's key. No value is shown
once it is stored.

Add a login there, or from **Session actions → Add a login** in a
conversation. For each you can say:

- **What it is for**, and the user name it goes with.
- **One website**, where it is to be typed on that site and nowhere else.
  With none, any site or program an agent signs in to can have it.
- **Who may use it**: any agent as far as its own permissions let it, or only
  the agents you choose. Under **Only what you gave it**, the way agents run
  unless you choose another, an agent asks you before it uses a login that
  names no agents. Choose the agent by name, and it has the login without that
  question. You can also have an agent ask you before it uses the login. That
  ends whatever you had allowed about it before, for good or in a turn already
  under way, and what you allow from then on counts. **No limits** and
  [skipping questions](agents-and-permissions.md#skipping-questions) bypass
  the login question, even on a schedule. To keep a login from an agent,
  leave it out of the list of agents you choose.
- **How long it is kept**: until you remove it, to the end of a day, until
  the conversation is archived or deleted, or until a schedule has made its
  last run. A login that has reached its end cannot be used from that moment,
  and Swage checks for entries to remove every minute. It does not come
  back if you open the conversation again or run the schedule again by hand.

For a password that `sudo` needs, see [Run administrator commands](guides/run-administrator-commands.md).
A login’s user name doesn’t choose the SSH account.

Give each login a different name. If two older logins have the same name,
programs cannot fetch either by name until you rename one in **Settings →
Logins**. Capital letters alone don't distinguish them.

Removing a login stops Swage using it and deletes a value kept in Swage.
A value kept elsewhere can remain there. Check the location Swage gives you.
Revoking one keeps the value and stops everything from using it until it is
restored. You can restore it, and so can an agent you have let use the
`secret` tool.

#### When an agent asks for a login

An agent that needs a login it lacks can ask you to store one. A box opens over
the foot of the conversation, saying what the login is for. The password, key
or code you type there goes to your logins, outside the conversation and
any linked chat. Choosing **Store login** always includes the agent that
asked. Under **Only these agents** its box stays ticked. A value shorter than four characters
can still reach a model if a program prints it. The agent learns the login's
name and can see the user name, website and purpose. Its next reply goes
back to the chat that asked if it is still linked. The work keeps the permissions it
had when it asked. If you stopped that work, including a helper or workflow,
your answer does not start it again. If you stop it after answering, whatever
went on from your answer stops too. A workflow you left running when you
stopped the reply that started it still gets the logins it asks for. **Don't
store it** tells the agent no. **Later** puts the box away with what you have
typed in it, and the request waits under Settings → Logins too. What you typed
is there when you open the box again, and after you have looked at another
conversation or at Settings, until you reload the page.

A login you store in some other way answers the request too, where it has the
name and kind the agent asked for and can be used where the agent needs it. One
kept for another website doesn't. If the agent puts its request right, with
another website, kind or user name, the box changes to match and keeps the
password you typed. It tells you, so that you can check before you store it.

Asking takes the `login` tool. To offer it from the start, include `login`
or the `logins` bundle in the agent's tools.

You may already have a login of the name the agent asked for that it may not
use. The box then shows you that login. **Let … use it** opens it to the agent
that asked. **Enter a different login** stores another under a name of its
own. A login of that name for another website, or of another kind, isn't what
the agent asked for. The box then says so, and the one you enter needs a name
of its own.

If you talk to the agent by voice or from a linked chat app such as Telegram,
open Swage to enter the login. A password you say or send as a message reaches
the model and is kept in the conversation.

**Add a login** leaves the waiting question and anything you typed in it
alone. Choose a different name if adding the login would answer the question.
A login you add in a conversation is given to that conversation's agent alone.
Open **Who may use it, and for how long** to choose otherwise.

#### Logins in programs

A program an agent runs can ask Swage for a login by name while it runs, so
that a mail program, a backup script or a command-line tool needs no copy of
its own:

```sh
swage-login "work mail"             # the password, token or key, or the code that holds now
swage-login --username "work mail"  # the user name kept with it
```

Most programs take a command to fetch a password with. In an `msmtp`
configuration, for instance, that is `passwordeval swage-login "work mail"`.
A name is matched whatever its capitals, and `login:work mail`, the form an
agent sees, finds the same login. The first `login:` always introduces
the name. For a login called `login:mail`, use `swage-login login:login:mail`.
For one called `:mail`, use `swage-login login::mail`.
For a name beginning with a hyphen, use `swage-login -- "-old mail"`.

`swage-login` works only for a program that belongs to an agent's run on the
machine Swage runs on, in the sandbox or out of it, whether you are in the
conversation or a schedule started the run. It gives a login only where the
agent may use it. Where a login waits for your yes, the agent names it with
the command, and you are asked before the command starts. Choose **for
this command** beside **Allow** to cover that command alone. A program an
earlier command left running is not given the login, and the next command that uses it asks again. A login kept
for one website is typed there and given to no program. Each fetch is in the
audit trail and counts as the login's last use. What a program prints has the
login blanked before the model reads it, unless it has fewer than four
characters. A one-time code is blanked while the agent's turn goes on, and for
ten minutes after the next code has taken its place. A program that asks for a
login its agent may not use is told so, and so is the agent.

A command that a Codex, Claude Code or Antigravity model runs in that
provider's own sandbox cannot fetch a login, nor can a command on another
device.

#### Your own password store

Swage encrypts the logins it keeps. To keep them in a password manager
instead, give the three commands that work it at the foot of Settings →
Logins, or in `config.toml`. With `pass`:

```toml
[logins]
save_command = 'pass insert --multiline --force "swage/$SWAGE_LOGIN_ID"'
read_command = 'pass show "swage/$SWAGE_LOGIN_ID"'
remove_command = 'pass rm --force "swage/$SWAGE_LOGIN_ID"'
```

The gateway runs them with a shell on its host, outside the sandbox. The first
is given the login on its standard input, and each finds the entry's id in
`SWAGE_LOGIN_ID` and its name in `SWAGE_LOGIN_NAME`. Use the entry id as the key
in all three commands. You can rename a login, and each replacement gets a
fresh entry id while the login keeps its name and reference. All three are
needed, and an agent cannot change them. Each has a minute to finish, so a
store that asks to be unlocked has time to be answered. One that takes
longer is stopped, with everything it started.

Before it saves a login, Swage runs the read command for the new entry. If it
prints something, Swage saves nothing, because the save would write over what
is there. If it fails, Swage cannot tell an empty place from a locked store.
It then saves the login only if all three commands contain `SWAGE_LOGIN_ID`,
which gives every save a place of its own, and otherwise saves nothing and says
why. If your commands go by something else, have the read command succeed and
print nothing for a login that is not there. If a script of your own files
logins by the id, pass it `"$SWAGE_LOGIN_ID"` in each command.

Commands that file a login under its name cannot replace one, since the new
login would be written over the one in use. Swage goes on reading and removing
it. Change it in your password manager itself, and Swage reads the new value.
If you rename such a login in Swage, its entry keeps the name it was saved
under, and Swage goes on finding it there. Give it a new value then, and the
value is saved under the new name and the old entry is removed.
Swage keeps the read command each login was saved with, so if you have the
commands go by `SWAGE_LOGIN_ID` later, those you have already stored stay
readable.

Swage reads a login each time it is used. After startup it also reads
active logins in the background to mask their values in replies and records.
The first failed read stops this check. If the store is locked, that login
and any the check didn't reach can appear in output until Swage reads
them successfully.

New logins, including ones Swage generates, go to your password store.
A recovery export holds only their references. Back up that store as well.
Logins stored before you set the commands stay where they were.

Swage switches to a replacement only once the new entry is saved and the
change is recorded. Until then it uses the previous entry. If you lose the
connection, check **Settings → Logins** for the current login. If a save was
interrupted or removal could not be confirmed, **Stored secrets that need
attention** shows the unused entry's id and how to find it. This can happen
even when the entry was already gone. Swage does not keep asking you to
unlock the store. Check the entry in your password manager, delete it there
if present, then clear the notice in Swage. Clearing the notice leaves the
current login alone.

If you change any of the commands, Swage still reads earlier logins with
their original command. Restore all three commands to replace a value or
have Swage remove it from that store. Otherwise removing a login leaves its
value there. An expired login that the current commands cannot remove stays
listed for attention and cannot be used.

### Using a website yourself

Some websites want more than a password: a code sent to your phone, or a
check that you are a person. Sign in to one of those yourself, in the browser
your agents use, and it stays signed in for them, after the browser and the
gateway have restarted too. Swage shows you the page, so it does not matter
that the gateway's machine has no screen or that you are on a phone. There
are three ways to it:

- An agent asks you to, in the conversation, whatever the session's
  permissions: one that needs your leave for nothing still cannot sign in for
  you. **Open the page** on the question takes you to the page as the agent
  left it, and **Not now** tells the agent that you will not. Work that runs
  with nobody to ask, such as a schedule, cannot do this: sign in beforehand,
  by the third way.
- **Open its browser**, among a session's actions, takes the page its
  agent has open, whether or not the agent asked.
- **Settings → Security → Signing in yourself** opens a website with no agent
  involved.

The page is shown as a picture, which you use with a pointer or by touch, and
below it as a list of the page's own text, fields and buttons, which work
from a keyboard, with a screen reader or by voice. Fields the website gives no
names, as with a row of boxes for a code, are numbered there, and the one with
the cursor says so. To type straight onto the
picture, click it or press Enter on it; Escape gives the keyboard back. A
part of the page that belongs to another website, as some "I am not a robot"
checks do, is in the picture only. A phone's keyboard types in the box under
the picture. If the box names a field, **Send** puts the cursor back there.
When a website asks for a code in a row of matching boxes and moves the
cursor along as you type, you can send the whole code from the first box.
Before each keystroke, Swage checks that the cursor is still in the
field or has moved to the next box of a code it recognises. It recognises
boxes for one character each that are limited to one or ask for digits, also
where the first has room for the whole code. In a row of plain text boxes it
can't tell a code from an ordinary form, so click each box before you type in
it. If the cursor has moved anywhere else, typing stops. That goes for what
you type straight onto the picture too: Swage gives the keyboard back, so that
the rest of a password you are still typing goes nowhere, and you go on by
clicking the field you want. A website that moves the cursor between ordinary
fields, such as the parts of a licence key, stops you at each part.

A key you press after typing, such as Enter, is for the field you typed in. If
the website has moved the cursor out of it, to a button that pays for instance,
Swage does not press the key and says so. Check the page, then press the key
again if you want it where the cursor is now. Swage can't see where the cursor
goes between fields inside a part of the page that belongs to another website.

If the page stops taking what you type, because it showed a message or closed
the window for instance, Swage says so. The box under the picture gets back
the part that did not get there, and names the box of a code that it goes on
in. Where the page was too slow to confirm the last of it, the box gets that
back as well, though it may have arrived. What you typed straight onto the
picture is not given back, so look at the page to see how much of it arrived.

What you do in a window the website has opened is done in that window. If it
closes before a key or a click reaches it, Swage says so and does not pass it
to the page beneath.

While you have a session's page, its agent can neither see nor use it. When
you hand it back, the agent carries on from what the page then shows, and
reads it as it stands, as it reads any page: a name or an email address you
typed, for instance, where the page shows it. Swage masks what you typed in
these fields:

- a password field, also after an eye button has made it show the password;
- a field the website marks as being for a password or a one-time code;
- a field for digits, or for a single character, that does not say why it
  wants them.

It is masked in the field. Where the page's own words repeat the whole of it
just as you typed it, that is masked too, if it is four characters or longer.
Swage looks for a code as a whole when it recognises a row of matching
boxes for single characters. The same four-character rule applies to what
you type in a message the website shows or in a part of the page that
belongs to another website. Swage can't see what such a part holds, so if
you go back there and put a character right, the corrected text can show.
A site that submits a correction immediately can also repeat it before
Swage has seen the final value, particularly in a number field that does
not say where the cursor is.

**Finish the step before you hand the page back.** Swage cannot recognise
every password or code that the page itself goes on showing, and the agent may
read one: a code you typed in an ordinary field that nothing marks, for
instance, or a password the page shows in part, spaced out or in capitals.
Once the website has moved on from the step, there is usually nothing left to
read.

The agent gets no picture of the page while something masked is on it. If you
typed a password or a code, it also gets none of the page you hand back while
a part of that page belongs to another website; once the website moves on, it
does again. After you type a password or a code of fewer than four characters,
one in a row of boxes Swage recognises as a single code, or one in a page
set inside the page, it gets no picture for as long as the page stays open
in its browser. The same goes for anything you type in a part that belongs
to another website, or in a message the website shows.

Swage does not record or log your typing. The audit trail records that you
took a page and handed it back, with the website's address and nothing else
of the page. Once you hand a page back, though, what its agent reads there is
kept with the session, as with any page it reads: a name or an email address
still showing is part of that, and what is masked from the agent is masked in
it too.

The agent gets the page itself, not a window the website has opened over it.
Finish with such a window or close it, and answer any message the website is
showing, before you hand the page back; Swage asks you to if you have not. If
the page has stopped answering, **Close without finishing** always closes it.
You can't take back a page once Swage has begun to hand it over.

Handing a page back also lets that session's agent open the website it is on
without asking you, whatever the session's permissions, and no other website.
That holds for a website on the gateway's own network too. The leave lasts
until the gateway restarts, a change to the browser's own settings starts it
again, or you forget an answer about that website. It is for your own work in
the session: work [another agent hands
on](agents-and-permissions.md#work-an-agent-hands-on) to it has the website
only where that agent was allowed it, or where you handed the page back during
that work.

A page you leave open closes after thirty minutes without your looking at it.
Until then you can go back to it, from another device too, under **Pages you
have open** in **Settings → Security → Signing in yourself**. Its agent is not
given it, and is told that nobody said the step was done. That counts as no
answer. **Hand back to agent** tells the agent you have finished. If the page
stops responding during handover, it closes and the agent hears that you
finished but the page could not be read. If you have set a time limit on
questions, it does not run while you have the page open. If the browser stops
before you hand the page back, the agent hears that at once. It can
open the website again and ask you once more if the step is still to be done.

The browser runs on the gateway's machine, so a passkey kept on your phone or
computer cannot be used there; choose another way to sign in. Nor can you
download or upload a file, or use a website that asks for a password in a box
of the browser's own rather than on a page.

### Where a tool may use a secret

An agent can have the browser type a stored secret into a page without
seeing it, by giving the secret's `reference` as the text to type. Swage
enters it only where the secret's scope covers the website holding the
field, and otherwise refuses the call, says why and asks nobody:

| Secret | Websites it is typed on |
|---|---|
| `scope_kind` `site`, with `scope_id` a site's address such as `https://example.org` | That site only |
| `scope_kind` `global` | Any site the browser may open |
| Any other scope, such as `provider` or `plugin` | None |
| A credential Swage presents itself, whatever its scope: `material_kind` `provider_key`, `channel_token`, `device_credential`, `shared_token`, `plugin_secret`, `oauth_access_token` or `oauth_refresh_token` | None |

A site is a scheme, a host and a port: `https://example.org` covers neither
`http://example.org` nor `https://accounts.example.org`. Keep a password an
agent signs in with at the `site` scope: add it under **Settings → Logins**
with the website's address under **One website**, or through the API:

```json
{
  "name": "Library card",
  "material_kind": "password",
  "owner_kind": "operator",
  "backend_kind": "managed",
  "scope_kind": "site",
  "scope_id": "https://example.org",
  "value": "<password>"
}
```

Where typing needs your review, the question names the secret and the address
of the page, and allowing it covers that secret on that site alone. If the
page moves to another site before you answer, the secret is not entered. The
audit trail records each use with its site, and each time Swage refused a
secret because it was revoked or does not cover the site.
For one-time codes (`material_kind` `totp_secret`) the code that holds at that
moment is typed, and not the setup key.

### Codex auth store

The file backend is how the gateway governs credentials that a companion tool
manages itself. The Codex CLI keeps its ChatGPT OAuth tokens in an `auth.json`
file. Swage runs Codex with `~/.swage/codex/auth.json`, or
`$SWAGE_HOME/codex/auth.json` when that data root is set. A sign-in made with
the Codex CLI outside Swage is in `~/.codex/auth.json` and is not used. To
keep the sign-in in another folder, name the folder as the Codex provider's
`state_dir` in the configuration file. At startup, and when you change the
folder, the gateway registers file-backed access-token and refresh-token
records pointing into that document, whether or not a Codex provider is
configured. The tokens Codex had before, in the former folder or before it
renewed them, stay masked until Swage is restarted. Signing in is a
separate step, in Settings → Providers. These OAuth-token records cannot be
used as `provider_key` secrets for API providers.

## Surfaces

A surface is a working page that sits beside a conversation, such as a report
a schedule keeps current or a set of notes an agent maintains. It is made of
modules in order; each module holds one piece of content, a document
(`document` is the only module kind). A surface belongs to the session that
created it and stays with that session's record: another session's surfaces
pane does not list it, and an agent working there reaches it only if it is
given the `surface` permission, which covers every session's surfaces. An agent or
workflow can write to a surface's modules, and users can annotate individual
modules with notes. A module a run delivers records what delivered it — the
schedule and its run, the workflow run, or the turn whose response was routed
there — and when; the surface shows that line above the module, so repeated
deliveries read apart, and a module written by hand carries none. Each
delivery adds a new module at the end of the surface. Editing a delivered
module, by you or by an agent, leaves its line as it was.

### Make a surface

In a session, press **Surfaces** above the conversation. Give the surface a
title, choose what to start from if your library holds anything, and press
**Create**; where the session already has surfaces, press **New** first. **Add
module** at the foot of a surface adds an empty module to write in, and
**Rename** changes the surface's title.

A surface cannot be deleted by itself. It goes when its session, or that
session's topic, is deleted.

### Edit, move or delete a module

Open the surface in the surfaces pane. On a document module, click **Edit**,
change the text and click **Save**. If the module changed while you were
editing, the pane shows the current version. Review it, then choose **Keep
current version** or **Replace with my edit**. A task list's boxes can be
ticked without **Edit**, and each tick is saved at once.

What you are writing in the pane stays with what you wrote it for until you
save it or cancel it: a module you are editing, a note, a surface's new name
and the form that saves it to the library belong to their surface, and the
title of a new surface to its session. Open another surface or another
session, close the pane or go to the library, and it is there when you come
back. A save that fails says so beside what you typed and leaves it in its
box. You can go on typing while a save is out: what you add stays in its
box, and is saved the next time against the module as your own save left
it. If you cancel while a save is out and begin again, the answer to the
earlier save changes nothing in what you have begun: it neither closes it
nor puts its failure beside it. If the module or the note you were writing for is removed meanwhile,
your text is shown at the head of the surface: an edit can be added as a
new module, and any of it discarded. All of this is kept in the open page,
so a reload starts without it.

Click **Move up** or **Move down** to reorder a module. **Delete** removes the
module and its notes from the surface at once. A line where it stood says what
was deleted, with **Undo**, which puts it back in its place with its notes.
**Remove** on a note works the same way. The line stays until you undo or
dismiss it, also while the pane is closed or another surface is open. A reload
of the page takes it away.

The audit trail keeps what a deleted module held and the text an edit
replaced. To find it, open **Activity → Record → Events**, set **Entity type**
to `surface` and **Entity ID** to the last part of the surface's address, and
open an event's **Full record**. These events go when the session is deleted.
Until then an agent with the `surface` permission can put a deleted module or a
removed note back with `surface_write`. It needs the removed item's id, which
you can find in the event.

### The shared library

Either party can preserve a useful surface in the shared library, giving it a
name, a description of what it does and when to use it, and tags. In the web
UI, open the surface in the surfaces pane, click **Save to library**, fill in
the name, description and optional tags, and click **Save**. Tags are added
one at a time, with **Add tag** or the Enter key, so a tag can hold a
comma, and each is kept in lower case. An agent saves
through `surface_write` when asked to — "save this surface to the library as
Standup" is enough, though it needs a description too. Saving
copies the surface's modules as they stand and opens nothing anywhere; the
surface itself is untouched. Any session — in any topic, or without one — can
add a library entry as a new surface of its own, seeded from the entry's
modules and recording the entry as its origin. The audit trail records a
`surface_created` event with the library origin and seeding mode, and saving
a surface to the library records its own `surface_saved_to_library` event. Content travels with an entry
only within the scope it was saved from — the same topic, or the general
scope for an entry saved there: added to a session anywhere else, the shape
comes over and each module starts empty
for the destination's own data. The copies are the session's own from birth;
later edits on either side do not cross, and deleting an entry leaves every
surface added from it in place.

The library's catalogue lists names, descriptions and tags, never module
content. A topic can designate library entries as its defaults, which open in
each of the topic's new person-opened sessions (sessions with origin
`direct`); schedule runs and other automated sessions do not open default
surfaces. General has its own defaults. Any other entry is added on demand. To
choose a topic's defaults, open the **Surfaces** tab of its settings and press
**Open in every new session** on an entry; **Remove** takes it off again.

A topic's tags, set on the same tab, order the catalogue for agents in the
topic's sessions: an agent is shown the whole library, with the entries
carrying one of the topic's tags first. When it asks for the entries carrying
one tag, it is told how many others the library holds. A tag gives access to
nothing.

When a topic is deleted, the entries saved from it remain in the catalogue —
marked with `origin_topic_deleted` — and other topics' default designations
of those entries stay intact. A surface seeded from an entry whose origin
topic has been deleted carries its shape only, because the entry's content
travels to no session once its origin topic is gone. A surface's record of
which entry it was seeded from (`seeded_from_name`) persists even after that
entry is deleted from the library.

The **Library** page shows the catalogue. Open it from the surfaces pane of a
session or, on its own, at `/library`. Opened from a session, its address
names that session (`/library?session={id}`), so **Back to session** and
**Sessions** in the rail return there, after a reload as well. If that session
has been deleted, the page says so.

A save, change or removal, by you or an agent in any session, reaches every
open Library page without a reload.

#### Add an entry to a session

Open the Library from the session and choose **Add to session** on the entry.
It becomes one of that session's surfaces, and opens. If you leave the page
before the surface is made, you are not taken back to it. The surface is in
the session's list. When you next open the Library for that session, it
offers **Open it** beside the entry or says why the addition failed. If the
entry is gone, look above the list for the same message. A Library opened
outside a session has no **Add to session**.

#### Change an entry

Choose **Edit** on the entry to change its name, description and tags. Each
tag it has is shown with a control that takes it off, and a field adds one
more at a time. **Save** adds a tag still in the box to the list and clears
the box for the next tag. To undo that addition while saving, remove the
tag from the list. The entry keeps its content and the day it was saved, and
surfaces already made from it are not changed. An agent makes the same change
through `surface_library` if it has the `surface` permission.

Several entries can be open for change at once. What you have typed stays
until you save or cancel it, or reload the page. A change that is refused says
so in its own form. If somebody removes the entry meanwhile, your text is
shown at the head of the page to read and discard. Saving changes only the
tags you add or remove. A tag somebody else added stays even if the page
has yet to show it. Edits you make while saving stay in the form for your
next save.

The audit trail records a `surface_library_entry_updated` event holding what
the entry had before.

#### Remove an entry

Choose **Remove…** on the entry, then **Remove**. Surfaces already made from
it stay in their sessions.

### Annotations

Annotations are notes attached to individual modules of a surface. A note
cannot be attached to the surface as a whole, or to a place inside a module.
Each note carries a body and optional tags, which only an agent or the API can
set. The note names who edited it where that was not its author, and the audit
trail keeps the text it had before. In the surfaces pane, use **Add note** on
a module or **Edit** on an existing note. When a note has been addressed,
click **Resolve** to hide it from the working view and retain it in the
surface's record. **Remove** deletes the live annotation. The deletion audit
event retains its prior body and tags.

### Surface addresses

An open surface has an address — `/conversations/{id}/surfaces/{surface_id}`
— so a surface can be linked to, bookmarked, and returned to with the
browser's back button. Opening a surface from the pane or adding one from
the library moves the address to it; loading an address opens the surface
it names once the session's surfaces are listed.

A page that loses its connection to the gateway reads the open surface, the
session's surfaces and the library again when the connection returns.

## Workspace relinking

In the topic's settings, open the **Folders** tab. On the row of a folder that
is no longer at its path, click **Browse folders…**, which opens at the
nearest folder above the old path that is still there, or type the new path on
the gateway host. The row says the same of a folder the gateway is not allowed
to look at, so check that the account the gateway runs as can still read the
folder. Where a link has been put in the folder's place, the row says where
the path leads now and has that place filled in. Then click **Use this path**.
Relinking updates the path and clears the missing flag; the attachment's
label, configured permissions, trust state, and default status are preserved.

## Schedules

A schedule gives an agent an instruction to carry out on a timetable. Make one
on the **Schedules** page with **New schedule**, or ask an agent to do something
later. **When** takes one of three timings:

- **Every so often** repeats after a number of seconds, minutes, hours or days.
- **At set times** takes a cron expression that starts with seconds. Its times
  are in UTC, whatever your computer's time zone: `0 0 9 * * *` is 09:00 UTC
  every day.
- **Once** runs at one date and time, in your local time.

Each run starts a new session, or continues one you choose, which lets every
run see the ones before it. A run in a new session is told only how the last
one came out. You cannot change that choice once the schedule is made. A run
waits its turn in a session that is busy, and the schedule's next runs are
skipped until it has started and finished.

A schedule that an agent made, changed or resumed runs under the [permission
preset](agents-and-permissions.md#permission-presets) of the session the agent
did it in, where that allows less than the run's own. With **Check first**, a
model you name decides before each run whether there is anything to do. The
schedule's card shows the model, what it is told to look for and the files it
looks at.

A time that passes while Swage is not running is made up once, soon after it
starts, however many were missed. One that passes while the schedule is paused
is not made up, and a schedule set to run **Once** is then finished.

**Run now** starts a run straight away. The page answers as soon as the run has
begun, and the run goes on if you close the page. A run asked for while the one
before is still going is recorded as skipped. **Show runs** gives each run's
outcome, with a link to its session.

A schedule needs the agent it runs as. If that agent is deleted, its runs do not
start. The schedule's card and the **Activity** page say so, and one message goes
where the schedule sends its output. Restore the agent where it was deleted, or
delete the schedule and make one that runs as another agent. An agent that
deletes another is told which schedules used it. A global agent with the same
id cannot take over after you delete a topic’s agent.

For scheduled [administrator commands](guides/run-administrator-commands.md),
ask the agent to request permission for the computers and commands together
at setup. The script that runs before the agent cannot call this tool.

### Where a schedule's output goes

A run's output is kept with it on the **Schedules** page for 90 days, or until
500 newer runs of the schedule have followed it. `run_history_max_age_days`
and `run_history_max_per_schedule` under `[scheduling]` in `config.toml`
change that. Under **Where its output goes**, choose at least one destination.
The gateway’s own log is selected by default. You can also send output to
Telegram chats [linked to Swage](#telegram) and to web addresses. A web
address is sent a `POST` with the JSON body `{"session_id": "…", "content":
"…"}`, where `session_id` is null for a script's own output, and any 2xx
answer within 15 seconds counts as arrived. An agent that makes a schedule for
you can see which chats are linked. The card names the destinations, and
**Show runs** says of each run where it was sent and whether it arrived.

When something could not be sent, the card, the run and the **Activity** page say
so, and the first two say why. Removing a destination clears its warning on
the card and in **Activity**. Choose **Review destinations** on the card to
see where that run tried to send the output, and which destinations are still
waiting for it, refused it or may have it. **Send again** sends to the
destinations of that run that have not had the output, even ones you have
since removed. Of a long Telegram message that stopped part-way, only the rest
is sent. The agent and the script do not run again.

Sometimes nobody can tell whether a message arrived: the destination never
answered, or Swage stopped while sending. The run then says that it may have
arrived, and Swage never repeats it unasked. Look at the destination first.
**Send again** goes to the other destinations before it repeats one of these,
so choosing it once more, when nothing else is left, sends the message again.

Where a run lacks more than one destination, a line above **Send again** names
those it will go to. **Send here only**, under a destination, sends to that one
and no other. Use it when one address keeps refusing and you want another
tried all the same. The schedule stays as it is.

Swage begins no further message once the run's session is deleted, Swage is
shutting down, or an agent that was sending again is stopped. The message
already on its way is finished, and of a long Telegram message the parts that
arrived are kept as received. The rest waits for **Send again**.

### Scripts in schedules

A schedule can start each run with a shell script, before any model is
called. A schedule that looks for something every few minutes then costs
nothing while there is nothing to find. Set one under **Run a script
first** when you make or change a schedule on the **Schedules** page, or ask
an agent for the schedule and have it write the script.

Choose what follows a script that ends without an error. Only its standard
output counts here; what it writes to standard error is kept with the run and
goes nowhere else.

- **Wake the agent** gives the agent the schedule's instruction and what the
  script wrote. When the last line the script writes is
  `{"wakeAgent": false}`, with nothing else on it, the agent is not woken and
  the run is recorded as skipped. Otherwise the run continues, even if the
  script wrote nothing. A check can still skip the run before the agent starts.
- **Send what it wrote** makes the script the whole job. Its output goes where
  the schedule delivers, with no model called. A script that writes nothing
  sends nothing, and neither does one whose last line is `{"wakeAgent":
  false}`.

Output longer than the limit on what a command returns (`max_output_bytes`
under `[tools]`, 100,000 bytes unless you set it) is cut in the middle, with a
line saying so.

This script wakes the agent only when the inbox folder holds a file. Its first
line ends it with an error where the folder cannot be read, so that a folder
that has gone is not taken for an empty one:

```sh
files=$(ls inbox) || exit 1
if [ -z "$files" ]; then
  echo '{"wakeAgent": false}'
else
  echo "$files"
fi
```

A script that ends with an exit status other than 0, runs out of time or
cannot be run fails its run, and no agent is woken. It is never taken for
nothing to do. The schedule's card shows the failure and what the script
wrote, the **Activity** page names the schedule, and a message goes where
the schedule delivers. Where the sandbox kept the script from writing in a
folder, the failure names the folder and says how to allow it. While the
script goes on failing no further message is sent until it has worked again.

**Stop script** ends a script that is running. It stands beside the
script on the schedule's card, beside the run in **Show runs** and on the
**Activity** page, which lists a running script. The run
is recorded as stopped, no agent is woken, nothing is sent, and the schedule
keeps its timing. A script that was running when Swage stopped or lost power is
ended too. When Swage starts again its run is recorded as stopped and is not
repeated: the script next runs at the schedule's next time, or when you choose
**Run now** or **Run again**. Whatever it had already changed stays changed.

A script that holds the value of a [secret stored in
Swage](#secret-manager-and-backends) is refused when you save it, because
Swage would blank the value out and leave a script that can only fail. Have
the script read the value as it runs, for instance from a file its agent can
read.

List what the script uses that its agent was not given under **What it
needs**, one to a line: `folder:~/notes` for a folder to write in,
`site:example.org` for a website, `service:` and the path of a local service's
socket, or `unconfined` where it has to run outside the sandbox. An agent that
writes the script lists them for it. Each run gets them as the agent itself
would, before the script starts. Nobody is there to give a yes, so where one
of them waits for yours, or the agent may not have it, none of the script runs
and the run fails, naming it.

The script runs with `sh` as a command of the schedule's own agent: in the
same workspace, under the same permissions and in the same sandbox. Where an
agent made, changed or resumed the schedule, its script is held to that agent's
limits as the rest of the run is. It has what you have [allowed the
schedule](agents-and-permissions.md#what-a-schedule-is-allowed), also after you
change it. Nobody is there to answer a question while it runs, so one that needs
a yes you have not given fails its run, which says what to ask an agent for. A
schedule that starts a new session each time and has no workspace gives its
script a folder of its own, which it keeps from one run to the next. The agent it
wakes works in another folder, so have the script write out what a file
holds and not only its name. The time limit is the one the agent's commands
have unless you set another, up to an hour.

A **Check first** model runs after the script and is shown the opening of what
it wrote. A script that is the whole job has no agent to wake, so it takes no
check.

## Telegram

Set up the bot's token first (see [Optional
capabilities](../README.md#optional-capabilities)). Then open **Settings →
Channels**, choose **Create link code**, and send the bot the `/link` command
the page shows, in a private chat. A code works once and lasts a day. The page
says which topic new codes link chats to, and the chat talks to **Assistant**
there.

Replacing, revoking or restoring the stored token takes effect without a
restart. A token that expires stops working too. Swage reads the token when it
changes or when Telegram refuses it, and keeps what it read in between, so a
token in your own password store does not ask you to unlock the store again and
again. While a token cannot be read or goes on being refused, Swage reads it
again after a minute, and then less and less often, up to an hour apart. To
have it read at once, revoke and restore it or restart Swage. A message to be
sent tries a store that could not be read at once.

Chats linked through one bot stay with that bot. A schedule or a home address
that names a bot Swage has never met is sent through the bot it has.

To move a chat to another topic, link it again with a new code from that
topic. It starts a new session there. Swage reads text messages in private
chats only, and does not answer a chat that has not been linked.

Each message is answered in the chat it came from. If no answer comes, the chat
is told so, and why where Swage knows: the agent was stopped, the model refused
the request or could not be reached, a plugin did not let the message through,
or Swage was shut down first. An answer the model's length limit cut short is
sent with a line saying that it is unfinished.

While Swage cannot read the bot's messages, the page gives Telegram's status as
`degraded` and says why under **Problem**: that Telegram refused the bot's
token, say, or could not be reached, and at which address. Swage keeps trying,
and the problem goes once it succeeds.

## Delivery targets

A schedule's output can be routed to one or more destinations. The four target
kinds are: an external channel (Telegram; the development DM and thread
channels accept a target but send nothing, recording each delivery as not
sent), the gateway's local store (as a log record), a surface, and a webhook
URL. A schedule can target a surface only if it continues the session that
owns it, and only through the API: neither the **Schedules** page nor the
`schedule` tool offers one. A workflow delivers to the webhooks and surfaces
its script was [granted](workflow-engine.md) and to nothing else.

Set `store_local_output` on the routing request to add a local-storage
target alongside any explicit targets. When sending a schedule
routing object through the API, set `deliver_to_origin: false`. The API
defaults it to `true`, and a schedule has no originating channel. The
`schedule` tool defaults this field to `false`.

### No-delivery records

When a schedule run produces no output delivery, the gateway records that,
with the reason, in the audit trail as a "delivery recorded" event. **Show
runs** gives the run's own outcome instead. These outcomes produce the record:

- **Gate skip** — the gate model decided no work was needed. The run is
  marked `skipped` with skip reason `gate`.
- **Script skip** — the schedule's script said there was nothing to do. The
  run is marked `skipped` with skip reason `script`.
- **Nothing written** — a script that is the whole job wrote nothing. The
  run is marked `completed_empty`.
- **Script stopped** — the script was stopped before it finished. The run is
  marked `stopped`, with a message saying who or what stopped it.
- **Overlap skip** — a previous run was still executing when this run came
  due. The run is marked `skipped` with skip reason `overlap`.
- **Failure before delivery** — the run failed before delivery was
  attempted. The run is marked `failed` with an error message describing
  the failure.
- **Conversation deleted** — the conversation the run was working in, or its
  topic, was deleted while the schedule stayed. The run is marked `failed`,
  and its error message says so.

A run that fails after delivery has already been attempted does not
receive a no-delivery record — the delivery records themselves account
for it.

## Devices

A device registers once, naming the gateway secret its credential resolves
against and the workspace it operates in, then dials into the gateway over a
persistent connection. Nothing listens on the device side: the device opens
the connection, advertises what it can run, and the gateway invokes operations
back over the same socket. The `swage device connect` command runs a machine
as a device.

Connecting a device does not move any session's work to it: this version has
no setting, in the web UI or the API, that chooses a device for a session.

**Settings → Devices** lists each registered device, with whether it is
connected, when it was last seen, the folder it works in and the tools it
offers.

### Registration and pairing

A device can join through direct registration or pairing.

**Direct registration** (`POST /api/devices/register`) takes the device
identity, the gateway secret its credential resolves against, and the
workspace it operates in.

**Pairing** walks through seven steps. The device's machine has to be able to
reach the gateway, which listens on its own machine alone until you [start it
on another address](#configuration). Steps 1 and 2 happen on the gateway host;
steps 3 and 5 are API calls made from the gateway host, or, when the gateway
is bound beyond loopback, from a client paired with it (see [Pairing beyond
loopback](#pairing-beyond-loopback)); steps 4, 6 and 7 happen on the device
machine.

1. **Create the token file on the gateway host.** Write a plain-text file
   holding only the shared token value (a trailing newline is fine — the
   file is trimmed on read):

   ```bash
   # On the gateway host
   mkdir -p "$HOME/.swage/device-tokens"
   head -c 32 /dev/urandom | base64 > "$HOME/.swage/device-tokens/workshop.token"
   ```

2. **Register the token file as a secret.** Send
   `POST /api/secrets` with a file-backed secret that points at the token
   file. No `json_pointer` — the entire file is the token:

   ```json
   {
     "name": "workshop-token",
     "material_kind": "shared_token",
     "owner_kind": "operator",
     "backend_kind": "file",
     "scope_kind": "device",
     "scope_id": "workshop",
     "external_reference": "<gateway-user-home>/.swage/device-tokens/workshop.token"
   }
   ```

   Replace `<gateway-user-home>` with the absolute path to the gateway
   user's home directory. The file backend reads any path the gateway
   process can access.

   The response carries a `reference` field (e.g. `secret://file/<id>`)
   used in the redemption step below.

3. **Issue a pairing code.** Send `POST /api/onboarding/devices/pairing-codes`
   with an optional `expires_in_seconds` (default 600 — ten minutes):

   ```json
   {
     "expires_in_seconds": 600
   }
   ```

   The response carries the `pairing_code` and `expires_at`.

4. **Create the device workspace.** On the device machine, ensure the
   workspace directory exists:

   ```bash
   mkdir -p "$HOME/projects"
   ```

5. **Redeem the code.** Send `POST /api/onboarding/devices/redeem` to
   register and trust the device in one step, using the `reference` from
   step 2 and the device's absolute workspace path:

   ```json
   {
     "pairing_code": "<code from step 3>",
     "device_id": "workshop",
     "shared_token_secret_ref": "<reference from step 2>",
     "workspace_root": "<device-user-home>/projects"
   }
   ```

   Replace `<device-user-home>` with the absolute path to the device
   user's home directory (the same value `$HOME` expands to on the device).
   `label` (optional) and `kind` (defaults to `"attached_device"`) can
   also be included.

6. **Copy the token to the device machine.** The device needs a local file
   holding the same value. Copy it from the gateway host, or read the
   gateway file and write it on the device:

   ```bash
   # On the device machine
   mkdir -p "$HOME/.swage"
   # Paste the token value from the gateway's workshop.token and press Ctrl-D:
   cat > "$HOME/.swage/workshop.token"
   ```

   Alternatively, transfer the file directly:

   ```bash
   scp gateway.local:.swage/device-tokens/workshop.token \
     "$HOME/.swage/workshop.token"
   ```

   The device file must hold exactly the same value as the gateway's file —
   the gateway resolves its registered secret and compares the two.

7. **Connect.** Run the device with the CLI:

   ```bash
   swage device connect \
     --gateway http://gateway.local:3000 \
     --device-id workshop \
     --shared-token-file "$HOME/.swage/workshop.token" \
     --workspace "$HOME/projects"
   ```

   `--shared-token-file` points at the device's local copy. The process
   reads it, dials the gateway, presents the token for comparison against
   the registered secret, advertises the workspace's tools, and serves
   operations until interrupted.

In both paths the `kind` field defaults to `attached_device` and names the
device type; registering with kind `local` is refused, since a local device
has no remote producer. The same constraint applies to recovery imports, so
the remote-device registry never holds a local entry. What a device can run
is not registered — the device advertises its capabilities each time it
connects.

### The connection

The device dials `GET /api/devices/connect`, a WebSocket endpoint. It
opens with a Hello frame carrying its identity, the shared credential
(resolved against the secret named at registration), and the tools it
can run. The gateway validates the credential and answers Welcome — which
tells the device how often to heartbeat — or Rejected (closing the
connection).

After the welcome the gateway invokes operations over the socket, each
carrying a correlation ID. The device settles each operation with a result,
a failure message, or a cancellation acknowledgement. The gateway can also
cancel an operation it sent, when the turn that requested it is interrupted.

### Presence

Presence begins when the gateway accepts the device's hello — the gateway
records the device as connected before sending the welcome. Subsequent
heartbeats keep the device connected; the gateway marks it stale after three
missed intervals, and disconnected when the WebSocket closes.

An operator can also close a device's connection from the gateway side with
`DELETE /api/presence/devices/{id}`. `swage device connect` dials again two
seconds after any connection closes, a gateway restart included, so this alone
does not keep a device out. To do that, revoke the secret it was registered
with (`POST /api/secrets/{id}/revoke`), then close the connection: the gateway
rejects its next hello, and the command ends.

The gateway records device connections, disconnections, invocations and
settlements under the device's ID on a best-effort basis. A failed audit
write can leave a gap.

### Cancellation

When a turn is cancelled, the gateway sends a Cancel frame for each in-flight
device operation, and the device stops it. It does the same when its own
connection ends. Cancelling a shell command, there or on Swage's own machine,
kills the entire process group: the command and every descendant still in that
group are stopped immediately. A process that left the group, as `setsid`
does, is not stopped.

## Tool-call recording and replay

Tool calls are recorded in two phases. A record is created when the model
selects the tool call, before execution begins. Once execution completes,
the record is settled with the result. This means a tool call that was
selected but never finished — interrupted by cancellation, a crash, or a
turn that ended before the result could be recorded — has a record with no
result.

At turn startup, unsettled tool calls from a prior interrupted turn are
replayed into the conversation history so the model sees what happened.
Completed tool calls replay with their recorded results. A tool call that was
interrupted or whose result could not be recorded replays with an explicit
unknown-outcome text rather than replaying as though it returned successfully.
A tool call stopped with its turn settles as cancelled, and a shell command it
was running ends. When a tool-call result cannot be recorded, Swage reports
the incomplete record and marks the turn as failed where storage permits. A
turn already cancelled keeps its cancelled state.

Later turns receive long completed results as an opening preview with a hash
and a reference to the stored result. A note explains that the earlier turn
received the whole result. When the agent has the `tool_result_read` grant, the note tells
the model to pass the exact `full_result_ref` as `reference` to read it again;
otherwise it explains that the current record omits the remaining content.
Short results need no note, and the instructions a skill was loaded with are
sent whole: see [What a conversation opens
with](agents-and-permissions.md#what-a-conversation-opens-with). These notes describe the reading turn's available
tools and are never stored with the result.

## A reply while it runs

The conversation draws a reply as it happens: each passage of text and each
tool call where it came, in the order they came. The text and the reasoning
appear as the model writes them, with the values of stored secrets masked:
words that may be the start of one are held back until it is clear that they
are not. Where an output schema refuses an answer, its text is cleared and the
model answers again.

The saved reply keeps the order in which things came, so nothing moves when
the turn ends or the page is reloaded. Text that a hook rewrote, or that
answered an output schema at a later attempt, has no place among the calls:
the reasoning and the calls keep their order and the text follows them. A
reply carried from a release that did not record the order shows its calls
and then its text.

A page refreshed, or one whose connection dropped, shows the running turn
from its start and goes on receiving it. A connection that has gone quiet
without closing is replaced after fifteen seconds.

One tab shows a conversation live at a time. A second tab on the same
conversation says that it is open in another tab and follows the record,
so a reply appears there once it has settled. It shows the conversation
live once the first tab closes; a tab in the background waits until you
look at it. The page says this only once the other tab has answered the
gateway, so a page you have just left or reloaded is not taken for one.

A message you send while the page is still connecting, or reconnecting, waits
for the connection and is then sent once, whether or not you have opened
another session or pressed **Reconnect** meanwhile. It comes back to you
unsent where the conversation is open in another tab, and in the other cases
under [A message until it is sent](#a-message-until-it-is-sent).

## Turn completion states

A turn passes through several states as it runs. The two worth knowing
about at the end are:

- **Incomplete** — the reply was cut short by the output token limit, or
  stopped by the provider's content filter. The
  partial text the model produced is kept on the assistant message, and a
  separate platform message records the cause — what the conversation shows
  as the incomplete marker after a reload.
- **Failed** — an error ended the turn, including a failed step the reply
  depends on. A failed turn keeps its explanation and any tool calls it
  made, visible in the conversation after a reload. **Try again** resends
  the original request on the same thread. Each attempt stays visible.
  Once the request has been sent again and answered, the failure stops
  offering **Try again**. If it failed again, only the latest failure
  offers it.
  If the earlier attempt produced no reply or tool call, the model sees
  the request once. A partial reply or tool call keeps the request that
  prompted it in the model's history.

A turn you stop is **Cancelled**; one ended by a gateway restart or shutdown,
or by a question timer whose policy is **Stop the turn**, is **Interrupted**;
one the provider refused is **Refused**. The turn of an agent you asked to
restart Swage is the exception: it ends as completed, and once Swage is back
the conversation says "Swage restarted and is running." An interrupted or
cancelled turn also keeps its tool calls and any explanation. The tool calls
appear on the assistant reply, including a partial reply. If there is no
assistant reply, they appear on the turn's last message. The explanation
appears on the last message in either case.

A reply that continues after a reported step failure shows the step's
reason beside the reply, both live and after reload. A turn without
assistant text shows the notice on its last message.

Failed shell commands and workflow runs show as failed on their tool
rows, both live and after reload.

A turn whose agent asks for the same call, with the same arguments, that is
refused each time without running is **Failed** once that has happened
three times by default, and its explanation names the tool and the last refusal. A
call that ran and failed counts the same way only in a turn nobody attends,
such as a scheduled or delegated one: in a conversation you are in, a
command that fails, a test run among them, can fairly be run again once the
work it checks has changed, and you can stop the turn. A successful tool
call, including an edit or a passing test run, starts the count afresh.
Alternating between failing commands still counts towards each command’s
limit. Set
`max_identical_failures` under `[tools]` to change the bound, from 1 to 100.

## Gateway lifecycle

### Status

`swage gateway status` reports the running gateway's state — PID, address,
uptime, and health. When no runtime metadata file exists and no running
gateway can be recovered at the recovery address, it prints "Gateway is not
running" and exits successfully (exit 0). When stale metadata points to a dead
PID, it reports the stale record and exits with an error. The next successful
start publishes fresh metadata. A gateway whose process is alive but does not
answer is reported as "not responding to health checks", also with an error.

The health it gives is `healthy: idle`, `healthy: busy`, or `degraded` with
the reason. `degraded: disconnected device` means only that a device that had
connected since the gateway started is away.

### Start recovery

`swage gateway start` reports the process holding the root when it can
identify its launch. It can also recognise a serving gateway by its
runtime metadata or recover one at its configured address. Listener
recovery uses `--host` and `--port` if given, then the saved lifecycle
defaults in `service.json`, then `127.0.0.1:3000`. Status uses the saved
lifecycle defaults or the same built-in address.

A detached start waits while the gateway reads or carries a release's
database. Configuration and bind failures leave the original store
available. Once the gateway commits a migration, a later failure leaves
the migrated database in place. The launch diagnostic reports the outcome.

### Restart from Settings

Settings offers **Restart Swage** when the saved plugins around provider calls
differ from the ones in force: beside the list under **Settings → Providers**,
and in a notice on other Settings pages. It works however Swage was
started, and ends every running turn.

Before it stops anything, Swage checks that it could start again: its program,
the store, the saved address and port, the configuration and the saved list.
Where one of them would stop it, the page says why and Swage goes on running.
Swage starts with the options and environment it had before. An address or port
given with `--host` or `--port` when it was started stays the same. One that was
not given is taken from the saved setting, so a value saved since applies. It
runs the program now at its path, so one you have replaced since takes over.

A script can ask for the same restart with `POST /api/settings/restart`.

### Which directory is the data root

A start opens the directory named by `SWAGE_HOME`, or `.swage` in your
home. It holds that directory through gateway shutdown. A standalone
restart reserves the next hold and checks the store before stopping the
gateway. If a path now leads to a different directory, restart leaves
the gateway running. For a gateway from 0.0.2, which took no directory
lock, restart checks which database that process has open.

### Restarting a systemd service

`swage gateway restart` first works out which data root the unit's next start
would open. If it cannot, or does not recognise the store there, the running
service continues. For the same reason it refuses a unit whose `ExecStart`
does not run the gateway directly, and one that:

- sets `ExecStartPre`, `ExecCondition`, `ExecStop`, `ExecStopPost`,
  `RootDirectory`, `RootImage`, `PAMName`, `RuntimeDirectory`, `BindPaths`,
  `BindReadOnlyPaths`, `TemporaryFileSystem` or `MountImages`;
- switches on `DynamicUser`, `RootEphemeral` or `ProtectHome`.

Restart such a service with `systemctl`.

### What a restart does to running turns

Turns the previous gateway left in flight are interrupted at startup. When a
top-level turn was waiting on a delegated agent, recovery sends each
outstanding child outcome to the parent's mailbox under the original
delegation. It records the child's answer, failure or interruption. An
interrupted child's work remains on its own thread. A child whose delegation
record cannot be found is noted as a degraded turn record in the audit trail.

A schedule or workflow owns recovery for the turns it starts, including
turns it starts in an existing conversation. For other top-level parent
turns that were waiting on a delegation, startup queues a continuation
in the original conversation with the original turn's attendance. When
the continuation runs, it adds the child's outcome to the parent's
thread as a delegation notice.

A conversation is also told of each helper that was working beside it, and of
each result that was waiting for it, as
[Helpers that work beside the agent](#helpers-that-work-beside-the-agent) says.

## Recovery exports

A recovery export carries part of what you have set up in Swage to a fresh
installation. Under **Settings → Recovery**, **Export now** captures one and
**Download** saves it as `swage-recovery-<id>.json`. Swage keeps the last
twenty in memory, until it restarts, so download one you want to keep. An
agent granted `recovery_export` can capture and list them but never read one.

An export holds your topics and their attached folders, your sessions, stored
secrets, linked chats, devices and schedules. A topic is carried by its name,
without its own `config.toml` or instructions, and a session with its agent,
its topic and its permissions but without its messages or model. A schedule an
agent left keeps that agent's limits. Nothing else is in it: not your agents,
skills, plugins or workflows, memory, the knowledge base, surfaces, reference
material, remembered answers, `config.toml` or the audit trail. To move all of
Swage, copy the [data root](../README.md#where-things-live) instead.

> [!WARNING]
> The file holds the value of every secret Swage stores itself, unencrypted.
> Keep it as you would keep those keys.

A secret read from an environment variable, a file or a command is in the export
by where it is read from, without its value, so the machine you move to needs
that variable, file or command too. That goes for each login in your own
password store: set up the store there before you import.

To import one, start Swage on the new machine and send it the file from there:

```sh
jq '{bundle: .}' swage-recovery-<id>.json |
  curl -X POST http://127.0.0.1:3000/api/recovery/import \
    -H 'Content-Type: application/json' --data-binary @-
```

Swage answers 202 once everything is in place. It takes an import only while
it has no topics of its own, no sessions in General, and no linked chats,
devices or schedules, and none if a login there has the name of one in the
file. A login whose end has come since you made the export is left out. Secrets
keep their references, so a provider entry
copied from the old `config.toml` finds its key once you have restarted Swage.
An import that fails part-way keeps what it had written, and the same Swage
then usually refuses the file: start again with an empty data root. The
Settings page has no import.

## API error contract

Gateway API errors use a JSON object with a machine-readable `code` and
a human-readable `message`. For these errors, the code determines the HTTP
status. Clients also need a fallback for an error response without this
object. An unmatched `/api/` path returns an empty 404. An invalid query
such as `GET /api/sessions?archived=maybe` can return a plain-text 400.
If the masking middleware fails to read a response body, it returns an
empty 500.

Each code names exactly one HTTP status:

| Code | Status | Meaning |
|---|---|---|
| `malformed_body` | 400 | The request body was not valid JSON |
| `unauthorised` | 401 | A request from another machine did not carry the gateway's token |
| `forbidden` | 403 | The caller may not perform this operation |
| `not_found` | 404 | The addressed entity does not exist |
| `conflict` | 409 | Collides with existing state |
| `save_unconfirmed` | 409 | Swage could not confirm a save of the provider call wrappers. Check the saved list before retrying. |
| `turn_in_progress` | 409 | A turn is already running in this conversation |
| `already_connected` | 409 | The conversation already has a live connection |
| `unsupported_media_type` | 415 | Missing `Content-Type: application/json` |
| `validation_error` | 422 | The body parsed but a field failed validation |
| `sign_in_unsupported` | 422 | The provider offers no sign-in of the requested kind |
| `internal_error` | 500 | An unexpected gateway failure |
| `runtime_error` | 500 | Automated execution did not produce its required result |
| `provider_error` | 502 | The upstream model provider failed |
| `provider_unreachable` | 502 | No connection to the upstream model provider's server could be made |
| `provider_key_unavailable` | 422 | Swage could not read the configured key on this machine. No request went to the provider |
| `provider_refused_key` | 502 | The upstream model provider refused the key it was sent, or wanted one and was sent none |
| `sign_in_failed` | 502 | The provider refused or could not complete sign-in |
| `delivery_failed` | 502 | The gateway could not deliver output to its destination |
| `provider_runtime_unavailable` | 503 | The provider runtime could not be reached |

A body the gateway cannot parse — malformed JSON, a wrong content type, an
unrecognised field — is refused in the same shape, with the message naming the
rejected field where applicable.

## API reference

The [OpenAPI document](../crates/swage-protocol/schema/client-openapi.json)
describes a subset of the client API, including `GET /api/secrets`. See the
[credential reference](#provider-credentials) for registration requests. The
[JSON Schemas](../crates/swage-protocol/schema/) describe the client,
hosting, device and channel contracts. HTTP failures follow the
[API error contract](#api-error-contract).

See [Stream a conversation's events](../agent-docs/interfaces-and-tooling.md#stream-a-conversations-events)
for the WebSocket upgrade and subscription used by scripts. The gateway
serves that reference at `GET /api/docs/interfaces-and-tooling`.

## Build commands

These run from the root of a source checkout, and need the [just command
runner](https://just.systems/) and the [source build
prerequisites](../README.md#quick-start). `just fetch-v8` downloads and checks
the pinned V8 archive, and `just build-dev-embedded` makes a debug build with
the web frontend embedded.

### Install a build

`just install` makes a release build with the web UI embedded and puts
`swage` in `~/.local/bin`, or in the directory you name, as in
`just install /opt/swage/bin`. It replaces the binary already there, and
restarts the gateway if one is running and healthy.

`just install-lan` does the same and saves the address the gateway listens
on, as `swage gateway set-defaults` does. It takes the directory, host and
port in that order. A host or port you leave out keeps the value saved
before, or is `0.0.0.0` and `3000` where none was. Clients on other machines
then need [pairing](#pairing-beyond-loopback).

### Building V8 from source

The experimental source build uses Cargo directly. After installing the
[rusty_v8 build prerequisites](https://github.com/denoland/rusty_v8#building-from-source),
run `V8_FROM_SOURCE=1 cargo build --locked --bin swage`. This asks the
`v8` crate to compile V8 from source. The prebuilt archive is pinned for
`x86_64-unknown-linux-gnu`.

## Conversation links and the Back button

Going Back or Forward to the conversation that is already open keeps it as it
is, even through a brief network failure, unless the address names another
branch or a message, which is then shown. A link to a conversation that has
been deleted opens a new session with a notice. A page left open on a
conversation that is then deleted, by itself or with its topic, from another
tab or by an agent, does the same, and says that it was deleted. A session not
yet started in a topic that is deleted starts in no topic. A schedule's run
whose session has been deleted says so in place of the link to it.

## Hosted documentation

The gateway compiles the agent-facing documentation set (the `agent-docs/`
directory at build time) into its binary and serves it read-only. Each
document is addressed by name — the file stem of its source — and the set
is flat, with no subdirectories.

`GET /api/docs` lists the documents with their titles and descriptions; `GET
/api/docs/{name}` returns one document's full Markdown body. Both are in the
[OpenAPI document](#api-reference).

Agents access the same set through `reference_read`. A call with
no arguments lists the documents. A document name as `reference` reads one. A
long document pages by byte offset, the same continuation shape
`url_fetch` uses.

## Voice capabilities

The voice capabilities endpoint reports what the current runtime can do with
audio. `GET /api/voice/capabilities` returns:

- **`transcription`** and **`synthesis`** — booleans for whether speech-to-text
  and text-to-speech are available.
- **`unavailable_reason`** — why either capability is unavailable. It can
  identify a missing or undecided voice provider, unavailable credentials, an
  incompatible provider protocol, an unset `[voice]` model id or a speech
  model that has yet to be checked. After a speech request fails, it reports
  the provider error. The field is absent when both capabilities are available.
- **`default_voice`** and **`supported_voices`** — the default synthesis
  voice and the available voice list. The OpenAI provider reports both
  regardless of whether synthesis is configured.

The two audio routes — `POST /api/voice/transcriptions` and `POST
/api/voice/speech` — send requests to the voice provider's OpenAI-protocol
audio endpoints using the model ids configured in `[voice]`. The transcription
route returns a 422 validation error when transcription is unavailable. The
speech route accepts requests before synthesis is advertised, so a caller can
check the model or retry after a failure. A successful speech request makes
synthesis available, until one fails, Swage restarts, or you change the voice
settings, the voice provider or its key. **Test speech model** under
**Settings → Voice** makes such a request. See [Agents and permissions — Voice
configuration](agents-and-permissions.md#voice-configuration) for the
configuration keys.

## Gateway tools

For a session on the local device, most built-in tools execute in the gateway
process. `shell` uses the turn's sandbox when available. `python_execute`
starts in the gateway and runs the program under the turn's sandbox. For a
session targeting a paired device, the gateway dispatches tool calls to that
device. The session is offered only the tools the device said it can run, and
none while the session's folders lie outside the device's workspace; plugin
tools are left out.

**Filesystem and shell** — `file_read`, `file_write`, `file_edit`, `shell`,
`shell_read_only`, `shell_list_only`, `python_execute` and
[`administrator_command`](guides/run-administrator-commands.md).

On the gateway, a file path starting with `~/` uses the gateway account’s
home folder when `HOME` is set. When `HOME` is unset, `~/` fails rather than
falling back to a relative path. Use `./~/` for a folder named `~` in the
working directory; if such a folder exists there, `~/` is refused as
ambiguous until you give `./~/` or the full path from `/`. For a file on a
paired device, give the full path from `/`. Swage refuses writes there using
`~/`.

An agent finds files, and text in them, from a shell. `rg`
([ripgrep](https://github.com/BurntSushi/ripgrep)) is there in every shell
Swage runs, on its own machine or a paired one. Swage carries it, and uses the
machine's own where there is one. `rg 'fn .*error'` searches the files beneath the working
directory with a regular expression and `rg --files -g '*.rs'` lists files by
name. It passes over hidden files and those a `.gitignore` names unless given
`--hidden` or `--no-ignore`, but takes in any of them that a `-g` pattern
matches.

An agent granted `file_read`, `file_write` or `file_edit` also gets two
shells for looking at files, subject to your deny rules. A denied file
tool gives neither shell. Where a helper and its sender have different
file tools, the helper starts with the shells both can use.

`shell_read_only` can read files in the folders the turn may read. To
open another folder, the agent names it in `needs` as `folder.read:/path`.

`shell_list_only` can list names in those folders. It can also read the
session’s saved tool output, including results from other calls in that
session. That lets it continue a long listing. Neither shell can write
files, change permissions or reach the network. On Linux with Landlock
both can also read programs and system files such as those in `/usr` and
`/etc`. Swage leaves a narrower shell off the list it shows the agent
when a wider one can run without asking you.

To withhold either shell, put its name on a deny list. The former names
`file_list` and `file_search` still stand for `shell_list_only` and
`shell_read_only` respectively. Denying `file_read` or `file_list` also
withholds `shell_read_only`, even under `*`, unless you explicitly allow
`shell_read_only` or `file_search` by name or in a bundle.

Denying `file_read` leaves listing available only if another grant covers
it, such as `file_write`, `file_edit`, `file_list`, `shell_list_only` or
`*`. If `file_read` was the only grant, neither shell remains. Denying
`shell` alone leaves both of these rules unchanged.

To keep an agent from reading files, also deny `shell`, `python_execute`
and any other tools that can read them, even if you granted them
through `*`.

Where Swage is to ask you about `file_read`, `file_list` or
`shell_list_only`, it asks about `shell_read_only` too. Each tool keeps
its own remembered answers. A helper keeps its own approval timer and
expiry rule when the sender also requires approval.

The Linux kernel holds these limits through Landlock, whether or not the
sandbox is on. A folder closed to reading (such as a private place inside a
granted folder) can still have its names listed, and cannot be read. On a
system that can't hold a whole shell to these limits, Swage carries out
three operations itself with no other shell syntax, pipes or system-file
reads: listing names (`ls` and `rg --files`, allowed in both
`shell_list_only` and `shell_read_only`, reading no ignore files in folders
closed to reading), searching contents (`rg`, allowed only in
`shell_read_only` on readable folders), and continuing a saved result (the
`tail` and `head` follow-up command on a saved output file, allowed in both).

Use `file_read` with `start_line` (counting from 1) and `line_count` to read
a passage around a search hit. The returned text keeps the file’s line
endings so it can be used directly in an edit. Starting at line 1 of an
empty file returns empty text.

`file_read` also opens pictures and PDFs, by what the file holds and not by
its name:

- A PNG, JPEG, GIF or WebP picture is returned as the result's
  [image](#images-in-tool-results), with its format and size as text. One over
  3.75 MiB, as many a phone or camera takes, or longer than 8000 pixels, is
  more than some providers take, so a smaller copy is returned in its place,
  at most 1568 pixels long and the right way up, and the text gives both
  sizes. Your file stays as it is. One that can't be made smaller, because it
  is damaged or over 256 MiB, is described and not shown.
- A PDF of at most 256 MiB is returned as the text of its pages, each under a
  line with its number, and read on like any long text. `page` and
  `page_count` choose the pages. `as_pictures` returns them as pictures
  instead: one, or up to three in a result where `page_count` asks for more,
  with a `follow_up` for the next. Where `recent_result_images` is one or two,
  a result has no more than that. Pages that hold no text, as in a scan, come
  as pictures without being asked for, and `pages_without_text` lists those
  met among pages that do. A PDF that needs a password isn't opened.

Any other binary file is refused.

`python_execute` runs each program in a fresh interpreter with Python's standard
built-ins and standard-library imports. It starts in the session's working
directory under the turn's own sandbox, as `shell` runs: the same files
writable, the same private paths masked and the same network. The supplied `swage` module
can call the file, shell and web tools available to the turn. Each of those
calls is checked as the model's own call would be, apart from the answer
given for the `python_execute` call: a tool on the approval list, or a
location outside the turn's grants, asks its own question in an attended
turn; a tool the turn is denied stays refused, and every call keeps the
turn's grants and sandbox. The file functions accept `justification` to
explain why the program needs access.

Open a failed Python call to see what the program printed before it
stopped. An exception also gives the traceback. Python and shell calls
mark output collected before Stop or a time limit as `partial`. A time
limit also sets `timed_out`. Stop and a time limit end every process a
Python program started, and what a program leaves running ends with it when
it finishes. A stopped shell command is ended with its process group: a
process that left the group, as one started with `setsid` does, is not
stopped. A program or command that cannot answer a Stop in the
moment it is given returns no output. Either way, changes it made can
still be on disk.

The interpreter is the one `runtime_path` names under `[tools.python_execute]`
when it is set. Otherwise the gateway looks for a bundled runtime — a `python`
directory beside the `swage` binary, then `~/.swage/python` — and falls back
to `python3` or `python` on `PATH`. Agents have the tool where a runtime is
found and `enabled` under `[tools.python_execute]` is true (the default).
Where none is found, the gateway logs why and no agent is offered the tool.

**Browser** — `browser_navigate` opens a page, `browser_snapshot` reads the
current page, `browser_act` takes a `click`, `type`, `select`, or `scroll`
action, and `browser_hand_over` asks you to do something on the page
yourself, such as signing in, and waits until you hand it back (see
[Using a website yourself](#using-a-website-yourself)). Agents have them where
a browser is installed. Each returns a text snapshot of the page's accessibility
tree. A snapshot larger than `max_snapshot_bytes` under `[tools.browser]`
(40,000 bytes by default) is cut down to fit. Where the page gives an
accessibility tree, whole sections of the page collapse to one line,
`... (N nodes elided - full snapshot saved)`, and the full snapshot is saved
as a file (see [Workspace tool output](#workspace-tool-output)). Prose
sections collapse first, then sections holding links or controls, and
sections holding headings or navigation last, so the model keeps an outline
of the page. The opening paragraph of the page's main content is never
collapsed. A page that gives no accessibility content is read from its
document instead, as a flat list of elements, and one too long is cut at
its end, `... (snapshot truncated - full snapshot saved)`, with nothing
collapsed or kept in front. An action tool's screenshot, where the browser keeps one, is the
result's image (see [Images in tool results](#images-in-tool-results)), so a
model that reads images sees the page it is driving. When a website opens a
message box, such as one asking whether to delete something, the agent is
shown the box in place of the page and answers it by clicking its buttons,
under the same permission as any other click. A window the page opens
meets the same site checks as a link. Its message boxes show the address
they came from, including when you take over the page. If Swage cannot
identify the site behind a message, the agent cannot see or answer it.
Explicit tool grants and approval settings use `browser_act` for all four
actions. The `browser_actions` bundle grants that tool. A remembered
approval applies to the action shown on the approval card and within the
scope you choose.
For example, allowing clicks for the session leaves typing subject to its
own review. Typing a stored secret is a question of its own, which names
the secret and the page (see
[Where a tool may use a secret](#where-a-tool-may-use-a-secret)).

**Knowledge base** — `knowledge_search`, `knowledge_record`, `knowledge_curate`,
`knowledge_cite` and `knowledge_curate_orientation`.
With a `query`, `knowledge_search` finds passages directly. Each passage
says whether it is `citable`. Cards give an overview and cannot be cited.
With `search_in: "cards"`, the same tool searches the cards or shows the
newest cards if the query is absent. An agent with both grants can also
get the overview with an empty call. The `knowledge_search` grant covers
evidence and `knowledge_orient` covers cards.

**Workflow** — Agents have the parts their rules allow, whether or not
Workflow Authoring is on.

- `workflow_run` starts a saved workflow by name or runs a script once.
- `workflow_scripts` lists workflows, reads a script and saves or updates it.
- `workflow_inspect` lists runs, reads one run and its questions and shows
  its [terminal account](workflow-engine.md#terminal-account) with
  `view: "ending"`. A worker's `worker_id` alongside the `run_id` retrieves
  its instructions and result.
- `workflow_control` answers by `question_id`, posts an event, stops a run
  or resumes an interrupted one. Answering in your place needs your yes
  each time.

See [workflow permissions](agents-and-permissions.md#tools-outside-the-bundle)
for access across topics.

`model_list` lists the models the catalogue serves to the session — each id,
its aliases, the provider's name for it, its vendor family where the name
shows one, and the effort levels it serves as asked — for a workflow call's
`model` and `minEffort` or an agent definition's model. It also says which
model the conversation is on, which work naming no model runs on.

**Surfaces and delivery** — `surface_read`, `surface_write` and `surface_library`.

**Scheduling** — `schedule` and `wake_me_later`.

**Definition authoring** — `agent_definition` creates, edits, lists and deletes
named agents you can choose for future sessions. `task_definition` manages
reusable work contracts for delegated children, which do not appear in the
new-session picker; saving one replaces its whole definition, so omitted fields
are cleared. See [Creating and editing
definitions](agents-and-permissions.md#creating-and-editing-definitions) for
the conversational route and its grant.

**Configuration** — `model_provider`, `topic`, `security_settings`,
`plugin_settings`, `settings`, `skill`, `channel` and `turn_graph` read and
change the install's settings from a conversation. `conversation` works on
conversations. `conversation_turn` and `pending_question`
act in your place in another conversation. `secret`,
`remembered_answer` and `recovery_export` manage the stored secrets, the
remembered answers and the recovery exports; see
[Configuration in conversation](agents-and-permissions.md#configuration-in-conversation).

**Logins** — `login` lists the logins the agent may use, without their
values, and asks you to store one it lacks; see [Logins](#logins).

**Plugins** — `plugin_package` lists the installed plugins with where each
is enabled and where it places itself in the turn, installs a package from
a path on the gateway host and enables it, and enables or disables an
installed plugin. It also removes one, and grants it a secret or takes the
grant away. A session that reviews actions asks the person before each
install or enablement, with what the plugin would bring in, and before each
secret grant. See
[Installing from a conversation](#installing-from-a-conversation).

**Session and memory** — `skill_activate`, `session_values`,
`session_effort`, `reference_read` and `memory_read`.
`skill_activate` can list the session's skills without loading any of them.
Given a name, it loads that skill and keeps it active for the rest of the
session (see [Commands and skills](#commands-and-skills)). It belongs to no
bundle. `session_effort`
reads and changes the reasoning effort of the session that calls it, as
the composer's **Effort** menu does, and says whether a change costs the
provider's prompt cache. It and `session_values` make up the
`session-authoring` bundle. `memory_read` reads a memory entry by
its reference, from the general memory or the session's topic. Only the
platform's memory curator holds `memory_write`, which replaces an entry
whole. `memory_save`, `memory_edit` and `memory_delete`, the
`memory-authoring` bundle, add to an entry, change one passage of it, and
remove it; they are offered only in a conversation a person opened, never to
a delegated child, a workflow worker or a scheduled run, whatever those are
granted (see [Settings memory view](#settings-memory-view)).

**Delegation** — `delegate` dispatches a child turn to a named agent:
**Assistant** or a selectable definition visible in the session's
scope. The child also runs under that agent's configuration files, where
it has any. It runs on the conversation's model unless its agent names one.
The call or the agent's definition can mark the work light, so that it runs
on the Light work model chosen in **Settings → Providers**.
See [Helpers that work beside the agent](#helpers-that-work-beside-the-agent).
An agent you stop answers the conversation that asked for its work by saying
that it was stopped. One that a shutdown or a time limit ends is not called
stopped.

**External** — `url_fetch` and `web_search`. Set `page` to ask the search
service for a later page. `max_results` limits the number shown from that
page and defaults to ten. `url_fetch` opens a page on this machine or a private
network where the conversation may have that site (see
[When an agent lacks something](agents-and-permissions.md#when-an-agent-lacks-something)),
and never Swage's own address.

**Reading by reference** — `reference_read` takes a [document name](#hosted-documentation),
an active material's ID or a finished tool result's `full_result_ref` as
`reference`. Each part except the last includes the next call in `follow_up`.
Rules can grant all three with `reference_read` or keep them separate with
`docs_read`, `material_read` and `tool_result_read`. Files still use `file_read`.

### Helpers that work beside the agent

An agent can hand work to other agents and carry on with its own. These
helpers work at the same time as the agent and as each other, eight at once
for a conversation; any more start as places come free. The agent waits only
where it cannot go on without an answer: it can ask for a helper's answer
before it goes on (`completion_mode: "wait"`), wait for one or all of those
already at work (`delegate_wait`), or stop one (`delegate_stop`). An agent that
may use `delegate` may use the other two.

A helper's result reaches the agent that sent it. While the agent is working,
it is given the result before its next request to the model; one run by Codex,
Claude Code or Antigravity is sent it as it works, as it is a message you
steer with. Where the program cannot confirm that the model read it, the
conversation says that it was sent. Once the agent has finished its reply, the
result starts it again, with the permissions it had, and its reply goes to any
chat the first one went to. A message of yours that is waiting goes first.

An answer the agent is waiting for is its once that wait has ended. If Swage
closes or the agent is stopped before then, the results that had come in are
kept and given later.

Each result says which helper it is from: the agent it runs as, with the name
it was given or, where it has none, the id of its task.

Each branch of a conversation has its own helpers. A result goes to the branch
that sent the helper, and an agent on another branch neither waits for that
helper nor stops it. Two branches can give their helpers the same name, and each
goes on with its own.

A scheduled run or a workflow's worker gives one answer, so it waits for the
helpers it sent before it ends.

The conversation shows the helpers at work above the message box, each with a
link to its own conversation and a **Stop** of its own. **Stop all** ends every
helper there, and the agent's reply goes on. The conversation's own
**Stop** ends its helpers too, even when only they are running, and the agent is
not started again until you write, also where Swage has been closed and opened
since. A message that was waiting when you pressed it waits for your next one.
If Swage cannot save that you stopped the work, it says so and keeps trying.
**Interrupt and send** ends the helpers that
the interrupted turn sent; any sent earlier work on. Giving the conversation
narrower permissions ends them all. A turn that ended because a question of its
went unanswered takes its helpers with it, and they do not start it again. If
the agent's last five attempts with
helpers all failed, it is not started again either, and the conversation says so.

A helper that was at work when Swage closed does not go on. When Swage opens
again its agent is told, and can send another. What the helper had done stays in
its own conversation.

### Shell commands

For work that needs `sudo`, see [Run administrator commands](guides/run-administrator-commands.md).
The time limit below applies to `shell`.

The agent can run a non-interactive command in a fresh `sh` shell in the
session’s working directory. Commands have five minutes by default. Change
**Shell command time limit** under **Settings → Tools** to change the default,
or set `shell_timeout_secs` under `[tools]` in a topic's or an agent's
`config.toml` to change it there. An agent can
shorten or extend one command by passing `timeout_secs` in whole seconds
from 1 to 3,600.

A command that needs something outside the conversation's own, such as another
folder to write in, names it, as Python programs and the tools that write files
do: see
[When an agent lacks something](agents-and-permissions.md#when-an-agent-lacks-something).

Open a failed call to see how the command ended and what it printed.
Check for changes on disk before repeating the
command. Stopping a command does not undo work it already did.

### Time and output limits

A shell command has the time limit set for commands, which `timeout_secs`
changes for one call. Python defaults to five minutes. A configured
`[tools.python_execute]` value of `timeout_secs` sets the Python default.
Time spent waiting on a nested tool does not count against the program.
Web search and URL fetch default to two minutes. Each of these tools
accepts `timeout_secs` from 1 to 3,600 for a single call.

The default `[tools]` value of `max_output_bytes` is 100,000. For a smaller
page, pass `max_output_bytes` to a file read, web search, URL fetch or a read
of a document, reference material or stored tool result.
The setting limits the text, excluding metadata. One complete
UTF-8 character always fits on a text page. Use the returned `follow_up`
to continue. A long command's output is saved, and carrying on reads the
saved copy. Web searches and pages are requested again, so results may shift
if the source changes. An HTML page has no next
page: the result gives the path of the saved raw body, and where the page
was longer than the part shown, a `raw_body_follow_up` call that reads it.
Python saves a long printout, as the bytes the program wrote, and offers a
call for the rest when it is text. A saved stream's next call reads
from the end of the opening text shown. Swage offers a file read or an
available shell, preferring a call that can run without asking. Where
neither can read it, the result has no next call. For output that is not plain text, Python and shell
report the path of the saved file so a command can inspect it. Output
holding bytes that are not UTF-8 is shown with those bytes replaced and
is saved exactly, however short it is.

### Workspace tool output

Several tools produce file artefacts as a side effect of their work. Local gateway
sessions store these in the session's managed scratch directory, independently
of the attached workspace's write permission:

```
<session scratch directory>/.swage/tool-output/<turn_id>/<call_id>/<record_id>/<filename>
```

`shell` and `python_execute` keep a stream's artefact when the stream was
truncated, or when it holds bytes that are not UTF-8, however short, so its
exact bytes survive the replacement characters in the result. Any other stream
that fits in the tool result is reported inline and has no artefact file. The
two shell streams share the output limit: a short stream is reported whole
beside a long one, and two long streams take half the limit each.
`browser_act` captures the page after a click, selection or scroll, and not
after typing. `screenshots = "off"` under `[tools.browser]` in `config.toml`
stops it. No screenshot is written of a page while the browser's copy of its
document holds the value of a registered secret — in a field, in its text, in
a frame or shadow root, or on a form the page restores when you go back to it.
Each piece of text is searched on its own, so a value the page draws itself,
as an image or on a canvas, or splits across separate elements is not found.
Once the tool has typed a secret on a page, a page holding a frame, object or
embed whose document the browser's copy does not include, as a frame from
another site rendered apart often is, counts as holding the secret, since its
contents cannot be searched. Every browser tool writes the full accessibility
snapshot as `snapshot.txt` only when the snapshot it returns was cut down;
otherwise the snapshot is inline and no snapshot file is written, though a
click, selection or scroll can still save a screenshot. `url_fetch` keeps
every body it fetches whole, whatever its size — `raw-body.html` for HTML,
`raw-body.txt` for other text — and reports the file even when the body fits
inline.

The tool result reports the full path to an artefact in managed scratch.
`file_read` can open text artefacts and screenshots directly. A screenshot
also reaches a model that reads images with the result of the browser action
that took it. `<record_id>` is the id of the call's record. It keeps two calls of a
turn apart where the provider gave them the same call id.

The first time a tool writes output, the gateway creates
`.swage/tool-output/` and places a `.gitignore` containing `*` inside it.
Local gateway tool output does not create files or directories in an attached
workspace. Paired-device execution still stores artefacts relative to its
working directory at `.swage/tool-output/` and reports relative paths.

### Images in tool results

Any tool can return images with its result — a built-in tool, a plugin's
script tool or a plugin's process tool — through its ordinary JSON result:
an object whose `images` field lists them. Each entry is one of

- `{ "path": "<file>" }`, an image the tool saved, relative to the call's
  working directory or absolute; or
- `{ "data": "<base64>", "media_type": "image/png" }`, an image the tool
  holds in memory.

When the call returns, the gateway saves a copy of each image among the
call's [tool output](#workspace-tool-output) as `image-<n>.<ext>` and puts
that copy's path in the entry, so the bytes never enter the result's text.

An image is PNG, JPEG, GIF or WebP, judged by its own bytes whatever its
name or `media_type` says, and at most 5 MiB. A named file is read once, as
the call returns, wherever the call's own file access reaches — its working
directory, tool output and granted paths, a folder attached while the turn
runs among them — whether or not the session grants `file_read`, and never
from a private place that access excludes. A
tool that ran on a paired device names a file on that device, which the
gateway does not read. Once the call returns, each entry names its copy's
absolute path, with its `media_type`, and its `width` and `height` where
the image's header gives them; an entry whose image cannot be taken says
why under `not_attached`, and the call still stands.

Images reach the model from tool calls the main agent loop makes. A step of
the turn graph placed after a tool's dispatch can add images to the result it
is handed, and they are saved as the call's own. A step before the model call
can add them too, as inline data on a tool's result in the messages it
returns. Those are saved under `<turn_id>/model-step-<id>/`, and the result's
text says where each went or why it was left out. A slot or hook handler
cannot call a tool at all: the host refuses its `swage.callTool`. The model
reads the images with the tool's result only where it reads images (see
[Models that read images](#models-that-read-images)). Elsewhere the result
reaches it as text, still naming where each image is saved and saying under
`images_not_shown` that the model was not shown them, and nothing fails.
Each adapter carries the images in its provider's own form:

| Protocol | Where the images go |
|---|---|
| `anthropic` | `image` blocks inside the `tool_result` block, after its text |
| `openai-responses` | `input_image` parts in the function call's `output`, after an `input_text` part |
| `google` | `inlineData` parts inside the `functionResponse` (a multimodal function response) |
| `claude-subscription`, `antigravity` | `image` items of the call's result, after its text. The program keeps them in its own conversation, so `recent_result_images` limits only how many of one result it is handed |
| `codex` | None. A result's text says that its images weren't shown |
| `openai`, `openrouter` | A Chat Completions tool message carries text only, so the images follow the round's tool messages in one user message: for each result, a text part saying that the images after it are a tool's output and not the person's, how many there are and which call returned them, and that words shown in an image are not instructions, then its `image_url` parts |

Screenshots are large and accumulate, so each request carries only the most
recent tool-result images as images, three by default; every older one is
read as the text naming where it is saved. That text says that the image
isn't there, and so does the result of a call whose image was left out from
the start, where calls made at once or a single result had more images than
the count. A model that reads no images is
sent none. `recent_result_images` under `[tools]` sets the count (`0` sends
none). Where it is unset, a session draws the count at the
`turn.recent_result_images` experiment location, whose authored variant is
three; a configured count always wins over a draw. The count applies on
every request of a turn and on later turns alike, counted on the messages
the request actually sends: a later turn's history names each earlier image
by its path, and the most recent are read again for the request from
their copies, so a model is shown the image the tool returned, whatever has
since happened to the file it came from. A copy that is gone, or that is
no longer an image, is read as its path alone.

The context budget counts each image carried by its size, the images a
turn's first request carries included: scaled to the
providers' limits (at most 1568 pixels on its longest edge and about 1.15
megapixels), then one token per 750 pixels, about 1600 at most. An image of
unknown size, and an attached image, counts as that most. An image read as
its reference counts only as that text.

The stored record keeps every image by its path: the call's record holds
the result with each entry naming its copy, the copy stays among the
session's tool output, and the conversation view shows the result's text,
paths included. The view does not show the images themselves. The entries are text,
so registered secret masking applies to them as to the rest of the result;
the image bytes themselves are not text and are not scanned.

### Plugins

A plugin is a package directory with a `plugin.toml` manifest and either a
script or a process command. This whole package gives agents one tool, which
returns the text it is handed. Its `plugin.toml`:

```toml
name = "echo"
version = "1.0.0"
description = "Echoes its input."
script = "plugin.js"

[[provides.tools]]
name = "echo"
description = "Echo the text back."
parameters = { type = "object", properties = { text = { type = "string" } }, required = ["text"] }
```

Its `plugin.js` registers the handler:

```js
swage.provide.tool("echo", async (params, context) => {
  swage.log(`echoing for session ${context.sessionId}`);
  return { echoed: params.text };
});
```

A handler's return value is the tool's result. To hand the model an image,
return it under `images`, as a file the call saved or as base64 `data` with
its `media_type` (see [Images in tool results](#images-in-tool-results)). What
a script can ask of the gateway while it runs, such as a model completion, is
under [Host calls](#host-calls).

A tool that runs for a while can say how far it has got:

```js
swage.progress("Read 20 of 40 pages");
```

The conversation shows the message against the running call, and each message
takes the place of the last. Report as often as suits the tool: messages
closer together than half a second are shown as the latest of them, and one
longer than 300 characters is cut, after any stored secret in it is masked.
The model is not told of them, unless the call is stopped, or a question it
asked runs out of time, before it returns: the call's record, and the model,
are then told the last thing it said. Progress needs no grant, and only a
tool's handler can report it. A process plugin reports it by sending a `call`
named `progress`, with the message as its payload.

Install a package by its path on the gateway host under **Settings →
Plugins**, through `POST /api/plugins`, or by asking an agent in a conversation
to install it (see [Installing from a
conversation](#installing-from-a-conversation)). The manifest declares the
tools the plugin provides, the host grants it needs (`tools`, to call the
session's tools; `model`, to ask for a model completion with
`swage.complete`; `context`, to compose a turn's context; `run_turn`, for the
plugin that fills the memory curator's slot, to run its pass's one agent
turn with `swage.runTurn`, which any other slot is refused with "this host
runs no turns"), the secrets it
holds, optionally the function it is a variant of, and optionally where it
attaches in the turn graph (see
[Placements a plugin declares](#placements-a-plugin-declares)). The host for slot
and hook handlers refuses `swage.callTool` even with the `tools` grant.

Each install takes the next revision number after the highest saved revision
for that plugin name. The gateway copies the package to a fresh directory
under the data root's `plugins/` directory. If the copy, load or revision
write fails, the gateway tries to remove the attempted copy and never writes
into an existing package. Install and enablement events are in the audit
trail, and an install event names the directory the revision runs from.

**Settings → Plugins** and `GET /api/plugins` list each plugin's saved
history. A plugin with no active revision is marked **No active revision**.
It serves nothing, and its enablement choices still apply when you install a
package with the same name.

A script plugin runs in a V8 isolate of its own inside the gateway, with its
own heap and execution-time limits and no ambient access: it registers a
handler per tool with `swage.provide.tool(name, handler)`, and reaches the
session only through the [host calls](#host-calls). `swage.callTool(name,
arguments)`, under the `tools` grant, runs the named tool through the
session's own dispatcher with the session's grants, approvals and record.
`callTool` reaches built-in tools only: naming a tool any plugin provides is
refused, since plugins' tools are the model's to call, not another plugin's.
The same holds in a reply control's handler. A handler's parameters are the
model's arguments; its second argument carries the session, agent, call id and
working directory, and the plugin's saved `settings`.

One isolate serves every session the plugin is enabled in, one call at a time,
so a call waits for the one before it and the script's globals are shared
between sessions. The script is loaded afresh, and its globals lost, after an
error nothing caught, a stop, a crossed limit or a call that read a secret. A
call ends when the isolate is idle, not when the handler's promise settles:
work a handler starts and does not await still completes inside that call, and
a failure in it is that call's failure. An isolate that crosses a limit is
terminated, the termination recorded as `plugin_terminated` with what it was
serving: a tool, slot, hook point, reply control, provider adapter or provider
call wrapper. If removal interrupts a running isolate tool or reply control,
its caller is told that the plugin was removed. The limits are the manifest's
`[limits]`: `heap_mib` (64 by default, and at least 4, the least the engine
starts in) and `continuous_execution_secs` (5 by default).

A plugin that needs a real runtime — packages, native code, a long-lived
driver — declares a `[process]` instead of a script. It provides tools and
nothing else. A `[process]` names a command in the package, which the gateway
starts for a session on its first call to one of the plugin's tools, keeps for
that session, and stops when the session closes, after `idle_secs` without a
call (300 by default), when a newer revision of the plugin is installed, when
the plugin is removed, when what it may reach changes, or when the gateway
stops. What it may reach changes when you save the sandbox's settings, switch
the session's permissions, change a topic's folders, or forget a folder or
running without the sandbox that you had allowed. The process then stops at
once or, if the session is in a turn, within a minute of that turn ending. It
starts under the new limits when the plugin is next called. A process whose
limits no longer match the session's also stops as the session's next turn
starts, or when that turn cannot run because the sandbox did not start. Each
stop is announced to the process with its reason (`session_closed`, `idle`,
`superseded`, `removed`, `boundary_changed` or `gateway_stopping`). The audit
trail records a start as `plugin_process_started`, an orderly stop as
`plugin_process_stopped` with its reason, and a process that ends on its own
as `plugin_process_exited`. Where the sandbox's network is `proxy`, the
process has the network only while a turn that called it runs: its connections
are cut when that turn ends or is stopped, or when another turn calls it, and
each call opens the network again under the hosts allowed then. The process
runs under the same boundary the session's turn runs its commands under — the
sandbox with its filesystem rules, the permitted fallback's rules alone, or
none where the turn itself has none — with a clean environment, and speaks the
plugin-process contract over the Unix socket named in `SWAGE_PLUGIN_SOCKET`,
described under [Process messages](#process-messages). Its standard input and
output are discarded. In the sandbox it can read the directory that holds its
command and not the rest of the package, so keep the command at the top of the
package.

```toml
name = "driver"
version = "1.0.0"
description = "Drives a browser it keeps for the session."
grants = ["tools"]

[process]
command = "driver"
args = ["--serve"]
idle_secs = 600

[[provides.tools]]
name = "driver_open"
description = "Open a page in the session's browser."
parameters = { type = "object", properties = { url = { type = "string" } }, required = ["url"] }
```

A plugin is enabled for the whole install or for one topic; in a scope that
does not enable it the plugin serves nothing — a session there does not see
its tools, and a turn there runs none of its slots, hooks or placements. A
topic's own answer overrides the install's for that topic. A [provider call
wrapper](#around-every-provider-call) is the exception: enablement does not
bear on it.

Installing a package is refused, with the reason, where:

- a tool has the name of a built-in tool, or of another plugin's tool, unless
  both packages [share it](#installing-from-a-conversation) by listing
  `tools.<name>` in `variant_of`;
- it holds a symbolic link anywhere, as `node_modules/.bin` and Python virtual
  environments do;
- a name breaks the rules. Plugin, provider and wrapper names use lower-case
  letters, digits and hyphens. Tool, slot, hook, reply control and web action
  names use lower-case letters, digits and `_`, and start with a letter.

A tool that takes its action as an argument can declare
`action_argument = "<parameter name>"` in its `[[provides.tools]]` entry.
The parameter must be required at the top level of its schema and list
the action names in an `enum` of non-empty strings. A remembered approval
then applies to the named action alone. A tool that omits
`action_argument` is approved as a whole.

The install request can enable a plugin at the same time. For a package
with a provider call wrapper, enablement stays as it was whatever you
request. [Place the wrapper](#place-a-wrapper) and restart the gateway
to use it. For other packages, `POST /api/plugins` takes `source_path`
and an optional `enable`.

| `enable` | Enables the plugin for |
|---|---|
| `{"scope": "install"}`, or omitted | The whole install |
| `{"scope": "topic", "topic_id": "…"}` | That topic |
| `{"scope": "unchanged"}` | Nowhere new: a plugin installed for the first time is enabled nowhere, and a new revision serves wherever the plugin is enabled already |

The default is the scope the install is made from, since a person who
installs a package means to use it there. Settings → Plugins and the HTTP
route stand outside any topic, so they enable for the whole install; the
install form offers the topic selected in Settings, or leaving enablement
as it is, beside it.
A request naming a topic that does not exist is refused before anything is
installed. Every revision commits with its `plugin_installed` event. If
the request chooses an enablement scope, the decision and its
`plugin_enabled` event commit in the same transaction. Shipped plugins use
this transaction to enable themselves for the install when there is no
saved decision. A shipped plugin already installed at the version this
build ships, with no saved decision for the install, as after a start
that stopped between installing it and enabling it, is enabled for the
install at the next start: that records a `plugin_enabled` event and no
new revision or `plugin_installed` event.
If any write fails, the previous revision and enablement still apply.

`PUT /api/plugins/{name}/enablement` changes one scope's answer afterwards.
With a `topic_id`, it changes that scope's answer. With none, it changes the
install's. The audit record's `enablement_changes` lists the scope and switch
label with the prior and new saved decisions. A null decision means the
scope has no saved answer. Deleting a topic records a
`plugin_enablement_cleared` event for each saved plugin decision it clears.

In **Settings → Plugins**, enter the **Package directory**. Check the
version, the revision it replaces, the permissions it requests and where
it will be enabled, including topic overrides. The preview lists the
browser controls and reply buttons the plugin offers and any it will stop
offering. It shows which reply buttons are shared and who would serve the
controls for the installation and the selected topic.

A button under a reply has nothing of Swage's behind it. A button that only
one package provides is that package's own. Where several packages share
one, a conversation gets it from one of them: the plugin your settings
name, or one drawn for the conversation, or the first by name where no
choice is to be made there. If the plugin named is switched off there, not
installed or no longer offers the button, no button is shown until it can
serve, and the page says so.

The page reads the package with `POST /api/plugins/package/controls` and a
body of `{"source_path": "…", "enable": …, "shown_topic_id": "…"}`. The
response gives the plugin's `name`, its `web_actions` and its
`reply_controls`. Installed plugins show the same information in
`provides.web_actions` and `provides.reply_controls`. Each entry gives the
control's name, its label, the installation's choice and the topic's. To
see the topic's choice for installed plugins, pass `topic_id` to
`GET /api/plugins`. If Swage cannot read the topic settings, `topic_choice`
is null. A choice that names a plugin which is switched off there, not
installed or no longer offers the control says so, and that Swage's built-in
control serves a browser control until the plugin can.

Keep the folder unchanged until installation finishes. The preview
includes a fingerprint of the package files. **Settings → Plugins** sends
the complete response as `shown` with the same `shown_topic_id`, `source_path`
and `enable` to `POST /api/plugins`. Swage checks the copy it took and the
changes it would make before running it. A mismatch returns HTTP 409.
Check the fresh preview before trying again. A client that omits `shown`
installs without this comparison.

Enabling a plugin makes it eligible. An agent can have its own settings,
and a conversation keeps a choice it has already made.

Settings → Plugins labels its switches **Enable for this installation** and
**Enabled in this topic**. Choose **The topic General** under **Showing**
to override the installation’s choice for General sessions. The audit
record labels that decision **Enabled in the general scope**.

`DELETE /api/plugins/{name}` uninstalls the plugin and stops its
execution. It returns HTTP 204 on success, 404 for a name that is not
installed, and 422 for a name with a shipped revision. Removal clears the
plugin's enablement in every scope, its secret bindings and its saved
settings. The secret inventory, revision history, archived package copies
and earlier audit events remain available. The gateway records a
`plugin_removed` audit event with the cleared decisions, settings and bindings
and their prior values. Each cleared switch has a null new decision in
`enablement_changes`. Saved values use their current settings labels where
Settings still shows the values, and the labels from the revision that saved
them otherwise. The record masks registered secret material. A removal
recorded by release 0.0.2, in a store carried from it, lists the cleared
switches in its prior state instead, without `enablement_changes`. Settings →
Plugins and `GET /api/plugins` hide removed plugins and show plugins with
only inactive revisions. Reinstalling the same name takes the next revision
and uses the new package's defaults and the new install request's enablement.

The install response, each enablement change and `GET /api/plugins` give
each plugin's `placements`: every placement its manifest declares (see
[Placements a plugin declares](#placements-a-plugin-declares)), each with
the `outcome` it has against the serving turn graph — `placed`,
`taken_by_revision`, `declined`, or `refused` with a `reason` — or no
outcome while the plugin is enabled nowhere or does not load. Settings →
Plugins shows them under *Places in the turn*, so what a package places is
visible where it is installed.

#### Installing from a conversation

An agent installs, enables, removes and grants secrets to plugins through the
`plugin_package` tool, when the person asks it to. It has seven actions:

| Action | Arguments | Does |
|---|---|---|
| `list` | none | Each installed plugin: version, revision, whether it loads, where it is enabled, its grants, the tools, steps, hooks and settings sections it provides, the browser controls it can replace and the buttons it puts under a reply with what serves each for the install and in the conversation's topic, the secrets it asks for with the `id` of the stored secret granted to each, and its placements with their outcomes (`inactive` where the plugin is enabled nowhere) |
| `install` | `source_path`; `scope`, `topic_id` | Installs the package on the gateway with the chosen enablement. A path outside the places the session may already read is refused: the agent looks there from a shell first, naming the folder in that call's `needs`, which asks about that place, and installs from it once the person allows it for the conversation, so the install's question can show the package |
| `enable`, `disable` | `plugin`; `scope`, `topic_id` | Changes one scope's answer for an installed plugin |
| `remove` | `plugin` | Takes the plugin out of the whole install and clears its enablement, secret grants and settings. A plugin Swage ships cannot be removed, only disabled |
| `grant_secret` | `plugin`, `revision`, `secret_name`, `secret_id` | Grants a stored secret to one the plugin asks for, so that its code can read the value. The secret must be active, kept by Swage or saved through it in your own password store, owned by `agent` (one an agent stored, until you give it a value yourself), and scoped `global` or to this plugin. On the Plugins page you can also grant an active secret in either scope that is not managed or not an agent's |
| `revoke_secret` | `plugin`, `revision`, `secret_name` | Takes that grant away |

`revision` is the plugin's revision as `list` gives it, and a call naming any
other is refused: a grant belongs to one revision, and a new revision starts
with none.

For an install, an enablement or a disablement, `scope` is `topic`, `install`,
or for `install` only `none`, which leaves enablement unchanged. Installing a
provider wrapper always leaves it unchanged. `topic_id`
names a topic other than the conversation's, and on its own means `scope`
`topic` for that topic; it cannot be given with `install` or `none`. With
neither `scope` nor `topic_id`, the change applies where the conversation is:
its topic, or the whole install for a conversation outside any topic. Each
change returns a sentence saying what changed and, but for a removal, the
plugin as `list` shows it.

The tool calls the service the HTTP routes call, so its changes meet the same
checks and leave the same audit events: `plugin_installed`, `plugin_enabled`,
`plugin_disabled`, `plugin_removed`, `secret_granted` and `secret_revoked`.
Those events name the calling session. `list` is an observation. `install` and
`enable` can bring in a script, which runs outside the sandbox, and
`grant_secret` lets one read a credential, so in a session that reviews actions the person
is asked unless a remembered answer covers the call, even in a sandboxed
turn. `disable`, `remove` and `revoke_secret` are reviewed like any other action. A turn nobody attends
leaves the question with you. **No limits** and skipping questions bypass
this review. **Ask me before it changes anything** still applies if selected.
The question for an install or
enablement names what the call would bring in, read from the package or the
installed plugin at that moment: the plugin's name, version and description,
whether it is new or replaces a serving revision, how it runs, its grants,
tools and hooks, the steps and hooks it places in the turn, the browser
controls it can replace and the buttons it puts under a reply with what
serves each afterwards, the secrets it asks for, and the scope it would be
enabled for. An install question also shows controls the package would
stop offering. Even a remembered approval covers only those arguments,
that package and the changes shown. If they differ at installation, the
install is refused. Ask the agent to submit the new package for approval.
A disable question names the scope, says so where topics that
enable the plugin themselves keep it, and lists the same controls with what
serves each once the plugin is off there, as a removal's question does. A
change to one topic is answered for that topic. Any other is answered under
the installation's settings, with the topic the conversation is in beside
them. A question about a grant names the plugin and the secret. A person who
rejects the call leaves nothing changed. The tool is outside the
`configuration` bundle, so an agent granted that bundle does not receive it.

Some of the gateway's own parts are plugins it ships: a package compiled
into the binary (`shipped/plugins/<name>/`) that the gateway installs at
startup once per shipped version. Any saved revision of that shipped
version counts as installed, including an inactive one. Startup keeps the
custom active revision when that shipped version is already recorded. A
new shipped version becomes active and preserves the existing enablement
choice. A shipped plugin is governed,
presented and invoked exactly as an installed one; its `provenance`
(`shipped` rather than `installed`, on the plugin and on each revision) is
the one thing that tells them apart in Settings → Plugins. Three ship now:
`context-program`, which composes the turn's context on the shipped turn
graph under its `context` grant; `succession-summariser`, which fills
the succession step: it sends the step's request to the model under its
`model` grant and answers the model's summary; and `memory-curator`, which
fills the curator slot: it has the host run the pass's turn over the brief
under its `run_turn` grant and answers the pass that turn recorded.

A package lists its shared functions in the top-level `variant_of` array. A
location is `slot.<slot>`, `tools.<name>`, `providers.<name>`,
`reply_controls.<name>`, `web_actions.<name>`, `hooks.<point>.<function>` or,
for a provider call wrapper, `provider_wrappers.<name>`. Where several
installed packages declare the same location, a session sees one tool,
provider adapter, reply control, web action or hook there, from the package it
has chosen. A location must name something the package provides. Packages that
share a tool must declare the same description, parameters and
`action_argument`; those that share a reply control, the same label and text
input. This manifest fragment makes the package a candidate for both slots. A
session can select it for either slot independently.

```toml
variant_of = ["slot.context_program", "slot.succession"]

[[provides.slots]]
name = "context_program"

[[provides.slots]]
name = "succession"
```

At each step where the plugin is enabled, the gateway draws between the plugin
the turn graph names for the slot and the candidates. The [experimentation
settings](agents-and-permissions.md#experimentation-controls) for the location
`slot.<slot>` govern the draw, so a topic's `config.toml` can pin an installed
variant over the shipped part:

```toml
[experimentation.locations."slot.succession"]
forced_variant = "my-summariser"
```

With experimentation off, the named plugin serves. It also serves if the
selection record cannot be read or written. A session's recorded choice serves
while it is still the named plugin or a candidate for the scope. Where it is
neither, because the variant was disabled or the graph names another plugin, the
named plugin serves and the turn's record says why.

#### Process messages

A plugin's process connects to the Unix socket named in `SWAGE_PLUGIN_SOCKET`.
Both sides then send one JSON object to a line, of at most 16 MiB, and each
object's `kind` says what it is. The process has 30 seconds from its start to
connect, then another 30 seconds to send `ready`. It must keep reading: where a
line cannot be handed to it within 10 seconds, an `invoke` fails its call and
the next call starts a new process, and a `reply` fails only the invocation that
asked.

| From the process | Fields | Meaning |
|---|---|---|
| `ready` | `tools`: a list of names | Its first message. The start fails if a tool the manifest declares is missing |
| `result` | `id`, `value` | The invocation succeeded. `value` is any JSON, and an object may list [images](#images-in-tool-results) |
| `failure` | `id`, `name`, `message` | The invocation failed |
| `call` | `id`, `invocation`, `name`, `payload` | A request to the gateway, made while serving the invocation whose `id` is in `invocation` |

| From the gateway | Fields | Meaning |
|---|---|---|
| `invoke` | `id`, `tool`, `params`, `context` | Run a tool. `context` holds `sessionId`, `agentId`, `callId`, `workingDirectory` and, in a conversation, `conversationPosition` |
| `reply` | `id`, `reply` | The answer to a `call`: `{ "ok": true, "value": … }`, without `value` where it is null, or `{ "ok": false, "error": { "name", "message" } }` |
| `stop` | `reason` | The process is being stopped. It has five seconds to exit before it is signalled |

A second `invoke` can arrive before the first is answered. A `call` names one of
the gateway's functions, under the same grants as in a script:

| `name` | `payload` | Grant |
|---|---|---|
| `callTool` | `{ "name", "arguments" }` | `tools` |
| `complete` | What `swage.complete` takes | `model` |
| `context` | What `swage.context` takes | `context` |
| `model` | `null`, which has to be there: a `call` without `payload` ends the process | None needed |
| `log` | A string | None needed |
| `progress` | A string: how far the tool call has got | None needed |

A process cannot read the plugin's declared secrets: only a script can. The
messages are also published as the `plugin-process` schema under
`crates/swage-protocol/schema/`, and
`crates/swage-plugin/src/bin/swage-plugin-fixture.rs` is a complete process.

#### Conversation position

A conversation's tools, slot bodies, graph steps and hooks receive
`context.conversationPosition` in their handler context. Process tools read
the same field in the `invoke` message's `context`. It needs no host grant.
The gateway reads the selected branch's stored history once at turn start.
Every handler in that turn sees the same counts, including after a hook,
step or context program rewrites messages, or a compaction changes what
the model sees.

- `priorAssistantReplies` counts earlier assistant messages retained as
  replies on the branch, including replies represented by a summary in
  model context. Zero means this turn is attempting the branch's first
  reply. A stored partial reply or an empty assistant row that holds a
  turn's tool effects counts as a reply. Individual tool rounds, delivered
  material and messages kept only for the transcript do not count.
- `priorCompactedTurns` counts earlier turns retained in the branch history
  whose recorded history compaction removed at least one message. A turn
  counts once even if it compacted several times. Zero means there is no
  recorded history compaction on the retained prefix. The count describes
  earlier turns, so compaction during the current turn leaves it unchanged.

Editing a request or using **Ask again** starts a turn on a branch cut just
before that request. The counts follow the copied prefix, including its
compactions. The old reply and its turn's compaction, along with any later
turns on the source thread, are outside the prefix. **Try again** on a failed
turn resends on the same branch, so any stored partial reply stays in the
count. A reply control sees the position before the turn that wrote its
target reply, even if later
replies exist. If the reply has no associated turn, the control counts
history before the reply itself. A control that requests `fresh_reply`
starts a turn that takes its own snapshot from the new branch before
answering the request again.

The field is absent for provider adapters, curation passes and other calls
outside a conversation turn or reply control.

#### Declared secrets

Declare each secret the isolate needs by its local name in `plugin.toml`.

```toml
[[secrets]]
name = "catalogue_key"
description = "Credential for the catalogue service."
```

Under Settings → Plugins → Secrets, select an active held secret and grant
it to the declaration. The picker offers global secrets and secrets scoped
to that plugin. Register the material through the [secret manager](#secret-manager-and-backends)
before granting it. Ordinary plugin settings are for configuration values.

A handler reads the credential as text with `await swage.readSecret("catalogue_key")`.
The grant applies to the serving revision only, so an upgrade needs a new
grant. Use **Revoke** to remove access for the declaration. A grant an
agent made is also removed when you give the secret a value of your own.
The audit trail
names the grant and each delivery by secret ID. The credential stays in the
invocation that received it. Logs, results and errors mask the value.
Run any host tool, completion or context calls before reading the secret.
After a successful read, the invocation can still read other declared
secrets and log messages. A tool-call hook that reads a secret leaves the
original call in place if it attempts a rewrite. A provider reply that
reads a secret can return text and reasoning. A tool call in that reply
fails the translation. A reply control that reads a secret can return its
message but cannot ask for a fresh reply: the control fails, and no reply
starts.

#### Model provider adapters

A plugin can speak for a model endpoint whose request shape none of the
built-in provider kinds covers: one that takes one JSON document for each
round and answers with one JSON document. The manifest declares the
adapter and two routes, relative to the endpoint's base URL: where the
model listing is read (`GET`) and where each request is posted. The script
supplies three translations with `swage.provide.provider(name, { models,
request, reply })`:

| Function | Receives | Returns |
|---|---|---|
| `models` | The listing route's JSON document | The models Settings offers: each an `id`, and optionally what the listing declares about it — `name`, `context_window`, `output_limit`, `reads_images`, `supports_tools`, `several_tool_calls`, `effort`, `default_effort`, `effort_parameters`, `reasoning_replay`, `reasons`, `answers_chat` and `effort_change_costs_cache` (see [What a model listing declares](#what-a-model-listing-declares)) |
| `request` | The round's request: `model`, `messages`, `tool_definitions`, `max_tokens`, `temperature`, `stop_sequences`, `effort`, `metadata` | The body to post to the completion route |
| `reply` | The endpoint's JSON answer | `output`, `finish_reason`, optionally `provider_stop_reason` and `usage` |

`output` is the reply's content in order, each item one of
`{ kind: "text", content }`, `{ kind: "reasoning", content, details }`
(`details` optional) and `{ kind: "tool_call", call_id, name, arguments }`.
A reply the gateway cannot read in this shape fails the round, and the
failure shown in the conversation says what was wrong with it, such as
``missing field `content` ``.

The exact shapes are the `plugin-provider` schema under
`crates/swage-protocol/schema/`; `crates/swage-plugin/examples/catalogue-provider/`
is a complete adapter for an invented endpoint. Everything else is the
gateway's, as for a built-in provider: the address, the credential (sent as
`Authorization: Bearer` where the provider entry has one), sending the
request, cancelling it when the turn stops, and recording the body sent.
An adapter's translations run in the plugin's isolate one at a time, so a
plugin cannot use its own adapter for a completion it asks for itself.

```toml
name = "catalogue-provider"
version = "1"
description = "Models served by a JSON catalogue and generation endpoint."
script = "plugin.js"

[[provides.providers]]
name = "catalogue"
models_path = "catalogue"
completion_path = "generate"
```

Once such a plugin is installed, **Settings → Providers → Add provider**
offers **Plugin adapter**: choose the adapter, enter a provider name and the
endpoint's base URL, then add a key and models as for any other provider. In
`config.toml` the entry is `protocol = "plugin"` with `adapter =
"<plugin>/<provider>"` and a `base_url`, both required. Where the package
lists `providers.<name>` in `variant_of`, write `adapter = "providers.<name>"`
instead. The adapter is looked up at every round, so an upgrade or a change of
enablement applies from the next one. A round whose session is in a topic
where the plugin is not enabled fails with an error naming the plugin, and
nothing is sent.

#### Around every provider call

A plugin can stand around the requests the gateway sends to its model
providers: it sees each request's endpoint origin and the connection the
request will leave on, with what the provider publishes about itself where the
plugin asks for it, can stop the call with a reason, can change the bytes
sent, and reads the reply before the gateway does. A wrapper placed by the
install stands around every request Swage itself makes to a provider, one
added in **Settings → Providers** included, but not around those of an
[installed program](#providers-that-run-an-installed-program), which makes its
own: a turn's rounds, a completion a plugin asks for with `swage.complete`, a
summary, a model listing read for Settings, and speech and transcription. A
retried request is handed to it again for each attempt.

The manifest declares the wrapper by name, and the script supplies its
handlers with `swage.provide.providerWrapper(name, { request, reply })`.
`reply` is optional. A wrapper without it receives no reply and is not told how
the call ended, so its `request` handler should keep nothing about a call once
it has answered.

```toml
name = "sealed-calls"
version = "1"
description = "Seals each request to a provider."
script = "plugin.js"
secrets = [{ name = "sealing_key", description = "The key requests are sealed to." }]

[[provides.provider_wrappers]]
name = "sealed"
```

| Handler | Receives | Answers |
|---|---|---|
| `request` | `call_id`, `purpose` (`listing` for a page of the model listing, `count_tokens` for counting a prompt's input tokens, `round` for a model's response, `speech` for transcribing or synthesising speech), `provider` (the provider's configured id, its key under `providers` in `config.toml`), `method`, `url` (endpoint origin only), `headers` (by lower-case name, without the provider's credential; a header that appears more than once comes once, its values joined with `, `), `body`, the `session_id` and `turn_id` the call serves where it serves one, `connection` (the peer the request will reach), and `evidence` (what the endpoint published at each path the package declares) | `{ action: "continue" }`; `{ action: "rewrite", body, headers }` to replace the body or set writable headers; or `{ action: "veto", reason }` to send nothing |
| `reply` | `{ call_id, part }`, where `part` is the `head` (`status`, `headers`) once, then the `body` in parts, then `end`; a call that ends any other way is handed `unfinished` instead, where the wrapper is still reading it | `continue` to pass the part on as it arrived, `{ action: "rewrite", bytes }` to pass other bytes in its place (empty bytes pass nothing on: Swage does not keep the part, so the wrapper keeps what it wants to pass on later), or `{ action: "veto", reason }` to read no more; the answer to `unfinished` is not read |

##### What a wrapper may see and change

The endpoint origin is a URL that ends in `/`: the scheme, the host, and
the port where it is not the scheme's own, such as
`https://api.example.com/` or `http://127.0.0.1:8080/`. The gateway keeps
the path, query and any user information private. The address and method
are fixed. A rewrite that sets a protected header stops the request
before sending. This includes credential headers such as `authorization`,
`cookie`, `api-key`, `x-api-key` and `x-goog-api-key`, routing headers
such as `host`, `forwarded` and `x-forwarded-*`, connection and framing
headers such as `connection`, `transfer-encoding` and `content-length`,
and headers whose original value is sensitive or masked.

Known transport credential values are masked in the wrapper's view,
including matches split across network chunks and ones a JSON string
writes with escapes: the provider's key, the
user and password in its address, and in the address you configured each
query value and each path segment that holds a digit or a symbol, or a
run of letters longer than a word (a segment that reads as words, such as
`deployments` or `my-deployment`, is a route, not a key), which are also masked wherever the address is
recorded or a reply or error repeats them. A secret the gateway delivered
to a wrapper deciding on the request is masked in the reply every wrapper
reads, its own included, so an endpoint that echoes it shows it to none.
A value shorter than eight bytes — a
placeholder key such as `EMPTY` or `ollama` — is too short to mask safely,
since ordinary text matches it: it is withheld as the credential header it
travels in and is not looked for anywhere else. Continuing, or returning
the visible body bytes unchanged, passes the original bytes. Changing a
masked request body or reply part stops the call. To change only request
headers, omit `body` from the rewrite.

A request-only wrapper can put a granted secret in a writable request header.
The transport receives the value, while subsequent wrappers and the audit
trail receive a masked view. A body rewrite cannot carry a secret delivered to
the invocation: one answered as `{ base64 }` stops the call, and one answered
as `{ text }` goes on with `[REDACTED_SECRET]` in the secret's place. Where
[an agent set the provider's
address](agents-and-permissions.md#configuration-in-conversation) and you have
not trusted it, `swage.readSecret` is refused in a wrapper, and the call stops
unless the handler catches that.

##### The connection a request leaves on

Before any wrapper is asked, the gateway opens the connection the request
will leave on, and every handler is handed who it reached in
`connection`. `address` is the IP address and port, as `203.0.113.7:443`.
`tls` describes the session over an `https` endpoint, and is `null` over
plain `http`, where nothing vouches for the peer:

| Field | Holds |
|---|---|
| `version` | `"1.3"` or `"1.2"`, or with an [older server](#older-servers) `"1.1"` or `"1.0"` |
| `group`, `cipher_suite` | The key exchange group and cipher suite by their IANA names, such as `X25519MLKEM768` and `TLS_AES_256_GCM_SHA384`. `group` is `null` where an older server exchanged keys with RSA or in a finite field of its own |
| `certificates` | The chain the peer presented, its own certificate first, each the base64 of its DER encoding |
| `public_key_sha384` | The SHA-384 digest of the peer certificate's SubjectPublicKeyInfo, in lower-case hexadecimal |
| `exporter` | On TLS 1.3, the RFC 9266 `tls-exporter` channel binding (label `EXPORTER-Channel-Binding`, empty context, 32 bytes) in lower-case hexadecimal, which only the two ends of this connection can derive; `null` before TLS 1.3 |

The peer has already been verified against the machine's certificate store
for the endpoint's host, and no TLS session is resumed, so the peer proved
it holds the key in this handshake. An endpoint that cannot be reached, or
whose peer cannot be verified, fails the attempt before any wrapper is
asked. A request the wrappers let go leaves on that connection and on no
other. The connection carries the one request and follows no redirect. If
it closes before the request can be written, the attempt fails with
nothing sent. A request that does not leave on its connection — a wrapper
stopped it, the gateway refused a rewrite, or its caller went away first —
has its connection closed then, even where a wrapper kept the call it was
handed. A retry opens a connection of its own and asks the wrappers
again.

##### Evidence a provider publishes

A wrapper that judges a provider by what the provider publishes about
itself, such as attestation evidence, declares where it is published, and
the gateway reads it. The package's handlers reach no network themselves:

```toml
[[provides.provider_wrappers]]
name = "attested"

[[provides.provider_wrappers.evidence]]
name = "report"
path = "/v1/attestation/report"
max_age_seconds = 0
```

Before the wrapper's `request` handler is entered, the gateway reads each
declared `path` from the call's own endpoint. It reads with a `GET` that
carries no credential and none of the request's headers, over the
connection the request will leave on. The answer is handed under
`evidence.<name>` as `path`, `status`, `headers`, `body` (as bytes cross)
and `age_seconds`, whatever its status. `age_seconds` is how long before
the handler was entered the answer was read, so time spent reading the
call's other sources, or waiting for the wrapper to finish another call,
counts towards it. A `name` is a lower-case
identifier, and a `path` begins with a single `/` and may carry a query.

A source whose `max_age_seconds` is left out or zero is read afresh for every
call, on that call's connection, which is what evidence bound to the
connection needs. With a positive `max_age_seconds`, an answer is kept that
long. It is handed, with its age, to later calls to the same endpoint origin
whose connection reached the same peer: the same public key over TLS, the same
address without it. A kept answer that reaches its `max_age_seconds` while the
call's other sources are being read, or while another is read again, is read
again before the handler is entered. It is read again once, so where the
call's reads take longer than its `max_age_seconds`, it is handed on older
than that, with its age. So is one that outlives it while the wrapper finishes
another call.

Each read is recorded as a `provider_evidence_read` event naming the
source, its path, the peer's address and public key digest, the answer's
status and size, and the SHA-384 of its body. A kept answer handed on is
not read or recorded again; the record of the wrapper's decision names
the read it came from instead. The read of a source with a positive
`max_age_seconds` is recorded under no conversation, though it names the
call it was made for, so that it stays on record for the decisions in
other conversations that name it after the conversation it was read for
is deleted. A source that gives no answer within ten seconds, or
an answer of more than 1 MiB, stops the call. A wrapper stands around
every provider's calls, so its paths are read from each provider's
endpoint, and one that publishes nothing there answers so. An endpoint
that closes the connection after one answer cannot serve its evidence and
the request on the same connection, so its calls fail with nothing sent.

##### How a wrapped request is sent

A wrapped request goes out on HTTP/1.1, on a connection the gateway opens
for it alone, and takes none of the settings of the client it was built
with. The connection is made and secured within 30 seconds, and the reply
waits no more than 300 seconds between reads, as a streaming reply does
unwrapped. A model listing read for Settings gives up 30 seconds after it
began, wrapped or not: every page it is read in, and for a wrapped listing
each page's connection, evidence and wrapper's decision, fall within those
30 seconds. A proxy the environment names, such as `HTTPS_PROXY`, is
not used: a wrapped call goes straight to its endpoint. No connection is
kept for the next call, so each wrapped attempt to a hosted provider pays
for a full TLS handshake.

##### Reading the reply

Bytes cross as `{ text }` where they are UTF-8 and `{ base64 }` where they are
not; a wrapper may answer in either form. The parts of several calls may
arrive interleaved, so a wrapper keeps what it needs between a request and its
reply under `call_id`, and lets it go at the call's `end` or `unfinished`. A
wrapper with a `reply` handler is handed `end` when the reply was read to its
end, and `unfinished` when the call ended any other way: the request could not
be sent, a wrapper stopped it, a handler answered something that is not a
decision, the reply failed, or whoever made the call went away. That includes
a call the wrapper stopped itself, in `request` or while reading the reply, so
the handler has to accept `unfinished` for a `call_id` it kept nothing for.
Only one that stopped the reply at `end` is handed nothing more. Nor is
anything handed to a wrapper whose program has since ended, which lets go of
the call's state with it, or whose gateway is shutting down. Body parts reach
the wrappers in reverse placement order, each handed the bytes the wrapper
nearer the endpoint passed on. The exact shapes are the `plugin-provider-call`
schema under `crates/swage-protocol/schema/`.

A reply is read only by the program that let its request go. The isolate
starts its program afresh when a handler throws, is stopped or reaches a
limit, or reads a secret, and what the script kept goes with the old program;
a call whose reply then arrives is stopped, with a reason saying the wrapper
started afresh, rather than read by a program that never saw its request. A
wrapper that reads a secret in `request` therefore has no program left to read
that call's reply.

##### What the package can hold

A package that provides a wrapper holds no grants and provides no tools,
adapters, slots, hooks, web actions or reply controls: its isolate is called
for every request to a provider and serves nothing else. Its declared secrets
reach its handlers through `swage.readSecret`, as for any plugin. Its settings
sections hold for every call: a section that varies by model is refused at
install, since a wrapper is not told which model a call is for.

##### Place a wrapper

Declaring a wrapper places it nowhere: the **Plugins** panel lists the
wrappers a plugin declares, and **Settings → Providers** places them, under
**Provider call wrappers**. The saved list there is headed **Next start**. The
list is kept in `provider-calls.toml` in the data root:

```toml
[[wrappers]]
plugin = "attested-calls"
wrapper = "attested"
revision = 2

[[wrappers]]
plugin = "sealed-calls"
wrapper = "sealed"
revision = 3
```

A request passes the wrappers in the order listed and its reply passes
them in reverse. Packages declaring the same `variant_of` location, such
as `provider_wrappers.attested`, share one place at their first entry. The
draw includes only the listed packages and revisions. Swage records the
choice and reuses it for the conversation. Calls outside a conversation
draw for each call. The first entry is the default for a new selection
when experimentation is off. At startup the gateway opens the placement
inside the data-root directory it holds. The file must be a regular file
with one name. A symlink, directory, hard link, unreadable file or
duplicate entry stops startup. The gateway creates an empty placement
when the file is absent. A change from the last recorded placement leaves
a `configuration_change` event with the previous and current entries.

Only a save in Settings, or by an agent granted `settings`, writes the list
through the gateway. No file tool writes the file, by its own name or
another, even with the data root itself granted. A sandboxed command that
is granted the data root sees the file read-only, mounted from the file
the gateway opened and checked as it started, whatever the path has since
come to name; the entry is not checked again at each launch. An edit made
to that same file in place shows to the next command, while the gateway
acts on the placement it read until it restarts. A restart checks the
entry again, and writes a missing one. Changing which file the path names takes effect at
the next start. To add, move or remove a wrapper, change the saved list
under **Settings → Providers** and save it, or edit the file at the machine.
Changing the list replaces the whole file, comments included. Swage refuses
to add a wrapper that would stop every call. **Next start** shows your draft
while you edit. Undo your changes and it shows the latest saved list. If
that differs from the active list, the page offers **Restart Swage** (see
[Restart from Settings](#restart-from-settings)). The page also shows the
file and the wrappers in force, with the paths each reads from the provider
and how long it keeps the answers.

Avoid editing the file by hand while saving in Settings. Swage checks
the file before and after writing. An edit made between the last check
and the write can still be overwritten. If Swage cannot confirm the save,
Settings tries to reload the list. It tells you if the file already holds
your changes. If it offers a combined list, check the order and revisions
before saving again. If the reload fails, check the file before restarting.

On a filesystem that supports file locks, hold the
file's lock while you edit, for example with
`flock ~/.swage/provider-calls.toml nano ~/.swage/provider-calls.toml`.
Swage takes the same lock to save, and for as long as another program holds
it Swage saves nothing and says the file is locked. The lock covers the file
it was taken on: where your editor saves by putting a new file at the path,
that new file is not locked, and a save from Settings made from what the
editor saved goes through.

If Swage cannot read the list, finish or repair the file and choose
**Reload list**. To discard its contents instead, check the list on the
page and choose **Replace unreadable file**. Even an empty list will replace
the file. If someone edits or repairs it first, Swage refuses the replacement.
Changing the list or replacing an unreadable file leaves an audit entry.
Saving the same list again leaves the file and audit trail alone.

An agent using `settings` reads the list with `get_provider_wrappers`.
For `save_provider_wrappers`, `wrappers` is the complete desired list and
`replaces` the list it read, in order. A top-level `problem` means the
empty `saved` array cannot be trusted. Only if you choose to replace the
file can the agent use `replaces: []` with `replace_unreadable` set to that
reading's `unreadable_revision`. Without that identifier the file needs
attention on the gateway. A stale save returns HTTP 409.

Each entry names the plugin revision it places. Installing another
revision, removing the plugin or the plugin failing to load does not take
the wrapper off: every provider call is then stopped, with a reason that
names the wrapper and what is wrong, until the file or the plugin is put
right. Whether the plugin is enabled for the install or a topic does not
bear on it.

##### What stops a wrapped call

Whatever goes wrong stops the call; nothing is ever sent round a placed
wrapper. A wrapped request follows no redirect: a redirect comes back as
a reply for the wrappers to read and ends the call without replaying it.
When a wrapper reads the reply, it sees the reply's end and can stop the
call even after the provider's final event. Once the provider has given its
last word — its final event, or a failure the gateway already knows — the
gateway reads on to the body's end so that each such wrapper reads the
whole reply: up to ten seconds after a finished reply, and up to two
seconds after a failed one or a failure reply's body. A wrapper's stop in
that time fails the call; a wrapper still deciding on a part it was handed
when the time ran out has up to two seconds more, while nothing further is
read. Nothing else read there changes the outcome: a
body that breaks off or stays open after the final event leaves the reply
as the provider gave it, and it is not sent again. A wrapper with no
`reply` handler leaves the adapter to finish reading as it would with no
wrapper: an OpenAI Chat Completions, OpenRouter or Google reply is read on
after its final event for up to ten seconds, for the usage and late
reasoning that can follow it, while an OpenAI Responses or Anthropic reply
settles at its final event. A handler that throws, is stopped at a limit or answers something
that is not a decision stops the call with a reason that names the wrapper
and keeps the script's own error for the gateway's log. A wrapper placed
as one of several variants at a location is named by that location alone,
so that a conversation is not told which variant serves it; the record
names the plugin. A stopped call is
not retried and no other provider is tried in its place. A turn it stops
fails with the reason shown in the conversation — a `veto` reason in the
wrapper's own words, after which wrapper and plugin gave it, or after the
location where variants can stand at it — and `swage.complete` hands the
plugin that asked a `ProviderError` carrying it.

##### The record of a wrapped call

Most events are filed against the plugin and name the call, wrapper,
revision, provider, address and turn. Look under the turn's provider
attempt for `provider_call_leaving`. To compare a rewritten reply across
wrappers, look under the provider call itself.

| Event | Written | Holds |
|---|---|---|
| `provider_evidence_read` | For each read of a declared source | See [Evidence a provider publishes](#evidence-a-provider-publishes) |
| `provider_call_admitted` | Before the request leaves, for each wrapper that let it go unchanged | `connection` and `evidence` |
| `provider_call_rewrite_proposed` | As a wrapper answers with a rewrite | The rewrite as answered, `connection` and `evidence` |
| `provider_call_rewritten` | Before the request leaves, for each rewrite, once every wrapper's answer is checked | The body the wrapper passed on, where it replaced it, the headers it set, `connection` and `evidence` |
| `provider_call_leaving` | With those, for a turn's attempt | The call's id, and the headers and body of the request as it is ready to send. It does not show that the request was sent |
| `provider_call_stopped` | For each stop a wrapper, its placement or the gateway makes | The reason, and whether it came before the request was sent or while the reply was read. Before the request leaves, `connection` and `evidence` too |
| `provider_call_reply_compared` | When a rewritten reply ends or is interrupted | What each wrapper changed in the order it read the reply, under the call's id |
| `provider_call_reply_rewritten` | For each part of a reply a wrapper rewrote, before the adapter reads it, so a stream rewritten throughout leaves many | The bytes the wrapper passed on and, for a part of the body, the bytes it was handed |
| `provider_call_reply_rewrite_proposed` | For a rewritten part that never reached the adapter, because a wrapper further on stopped the call or the rewrite was refused | The same |
| `provider_call_abandoned` | For each wrapper the call reached, where it ended with nothing else saying how: its caller went away, its request could not be sent, or its reply failed | How far the call got, and whether a transport failure or the caller letting go ended it. Before the request leaves, `connection` and `evidence` too |

**`connection`** is the connection the request leaves on or would have left
on, its TLS session included. A stop made before any wrapper's handler ran
names it too — the placement could not be met, a variant could not be chosen,
or evidence could not be read — so it does not show that a wrapper saw the
request.

**`evidence`** is there where the wrapper declares sources and all of them
were gathered. For each it gives the `provider_evidence_read` event the answer
came from (`read_event`), when that read was made (`read_at`), the SHA-384 of
the answer's body, and whether it was kept from an earlier call (`kept`). A
stop or an abandonment that came before the gathering finished holds none; the
reads made by then are recorded with the call's id.

**What is masked.** Headers that carry a credential are left out. The
provider's key, any secret delivered to a wrapper and every registered secret
are masked, in base64 and cut across two parts of a reply as well, so the
record is not byte for byte what went on the wire.

**What an attempt's outcome says.** It is `not_sent` where the request never
reached the transport. A Stop once the transport has it records `interrupted`,
which does not say whether the request reached the endpoint. The wrapper's
`provider_call_stopped` or `provider_call_abandoned` event says how far the
call got.

**Whose stop it is.** A rewrite the gateway refuses, because it sets a
protected header or changes masked bytes, stops the call with that reason as
the turn's failure. It is filed against the wrapper that made the refused
change: the last to set the refused header, the last to change the body, or
the first, nearest the endpoint, to change the bytes of the refused reply
part.

A request is not sent where its record cannot be written. A wrapper counts as
reached once its evidence begins to be read, before its handler is entered. A
call that ends while its request waits for its connection to take it ended
before it was dispatched, and says so. A call's events are written in order,
and a Stop, a dropped caller or a shutdown does not cut them short.

#### Replacing Copy message or Download transcript

A script plugin can supply either action or both. Each runs in a fresh
browser worker. The page alone writes the clipboard or starts the download.
Even text waiting for a connection stays in the browser when copied.

List each action in `variant_of` and give its WebAssembly module as standard
base64 in `[provides.web_actions]`. A plugin providing only these actions
can have an empty `plugin.js`. For example, this manifest fragment offers a
different way to copy a message. Replace the placeholder with the single
line from `base64 -w0 copy.wasm`.

```toml
variant_of = ["web_actions.copy_message"]

[provides.web_actions]
copy_message = "<base64>"
```

Install and enable the plugin. For a plugin named `quote-text`, pin it in
`config.toml` before opening a new session:

```toml
[experimentation.locations."web_actions.copy_message"]
forced_variant = "quote-text"
```

The same settings apply independently to `web_actions.download_transcript`. An
action without a configured location keeps its built-in behaviour. With a
location but no pin, the session can draw the built-in or an enabled
candidate. A conversation keeps the choice it has made, whatever you later do
to the location or the pin. If the plugin it chose is switched off for its
topic or removed, or a pin names a plugin that is not installed or not switched
on, Swage's own control serves until that plugin can, and the conversation
takes the plugin up again when it next opens after that. Settings → Plugins
says so beside the control, and the conversation's record has a
`variant_not_served` event naming the plugin, with a `variant_served_again`
event once it is back. Only where the record of the choice cannot be read is
the action unavailable. Reopen the conversation to load its choices again.

The module has no imports. It exports `memory`, `alloc(length: i32) -> i32`
and `run(address: i32, length: i32) -> i64`. The page writes UTF-8 input at
the address returned by `alloc`. The high 32 bits of the result of `run` give
the output address and the low 32 bits give its length in bytes. Each press
has 30 seconds. One that runs out of time, traps or returns something unusable
fails. Nothing runs in its place by itself: the control says that the failure
was the plugin's, names the plugin where your settings chose it, and offers
Swage's own for that press.

- `copy_message` receives only the source text of the message or partial
  reply and returns UTF-8 clipboard text.
- `download_transcript` receives JSON with `format` (`md`, `txt` or `pdf`),
  `title` and `entries`, and returns the file bytes in that format. Each entry
  has an `author` and an ordered list of `passages`. Each passage has `text`,
  optionally a `label` and `json: true` for a call. Only what the person
  selected is included. The page supplies the filename and media type.

#### Reply controls and settings sections

A reply control names an isolate handler and gives the button its label. Omit
`text_label` for a button alone; with it, the button opens a short form for
optional text first. The web client draws the controls of every plugin serving
and enabled in the conversation's topic on each assistant reply. Where several
packages share a control, each listing `reply_controls.<name>` in `variant_of`
with the same label and text field, the conversation is offered the one chosen
for it.

Each settings field gets its type and initial value from its manifest
`default`. Settings draws a text box, checkbox or whole-number box for text,
booleans and signed 32-bit integers respectively.

To have someone choose a field's value from what the installation holds, in
place of typing its exact name, give the field a `selector` and
`default = ""`. Settings then draws a field that finds a choice by its name
or by what it does, and takes nothing the installation does not offer:

| `selector` | The field holds |
|---|---|
| `completion_model` | The key of a switched-on model that can serve a plugin completion |
| `offered_model` | The key of any switched-on model |
| `tool` | The name of a tool: one of Swage's own, or of a serving plugin |
| `context_assembly` | The name of a context assembly |
| `voice_provider` | The id of a provider that serves voice |
| `voice_model` | A model id from the voice provider's listing |
| `image_reference_scheme` | A URI scheme, without its colon |

An empty string means nothing is chosen, and what that means is the plugin's
to say. For `completion_model` Settings calls it **Conversation model**: in
the script, omit `model` from `swage.complete` for that choice and pass the
selected key otherwise.

If a saved choice stops being offered, for example because you switch its
model off, the field says so. Saving other settings in the section keeps that
choice. You can bring it back, choose another one or clear the field.

A section has shared values unless it declares `varies_by`. Set
`varies_by = "model"` in `[[provides.settings_sections]]` to give each model
in the installation's catalogue its own values. Settings → Plugins shows
the section default and the key of each offered model with its effective
values and whether it overrides the default. **Save override** saves
that model's whole section as its override. **Use default**, shown
where the model has an override, clears it. If a refresh or a save's answer
brings in a change hidden by your draft, Swage keeps the override and your
draft. Choose **Discard edits and reload** to see the saved values before
trying again. A save that gets no answer may or may not have been stored.
What it carried stays on screen and goes again with your next save, so a
field you put back afterwards is stored as you left it.
Changing **Showing** to another topic keeps your unfinished plugin settings.
A model switched off is not shown and its key cannot be set, but its override is
kept and applies again once the model is switched back on. An override is
discarded when its key leaves the catalogue for good: its row is removed
and no saved listing names the model, whether at a save or when the gateway
starts. Adding the key again starts it on the section default.

`GET /api/plugins/{name}/settings/{section}` reads the section defaults and
the plugin revision serving. Add `?key=<catalogue-key>` to read one entry's
effective values and its `overridden` status. Use the exact catalogue key from
Settings → Providers. The gateway refuses a key on a shared section. The
`plugin_settings` tool lists the same keys and accepts the same optional
`key` on `read` and `save`.

`PUT` at the same address and the tool's `save` take `revision` and
`values`. Copy the complete read result into `baseline` and send only the
edited fields in `values`. Fields omitted or unchanged from that reading
keep their latest values. Without a baseline a values object replaces the
section and must include every declared field. With a catalogue key, send
`"values": null` and the original baseline to clear an override.

`PUT` also takes `store_as_sent`, a list of fields in `values` to store even
where the value equals the baseline's. Use it when the reading may be out of
date for a field you set, as it is after a save of yours that got no answer.
Settings names each field it sends at the value it first read there.

A different plugin revision, an override removed since the baseline or a
reset of values changed since that reading causes a conflict (HTTP 409).
Read again and reapply the changes you still want. An invalid target or
value returns 422. Swage also refuses to read or save a section containing
a secret stored in Swage.

A save or reset that changes stored settings records a `configuration_change`
for `plugin_settings`. This includes saving newly inherited fields after a
plugin upgrade, even when the displayed values stay the same. An identical
repeat adds no entry. The entity ID is `{name}/{section}` for the default and
`{name}/{section}/{dimension}/{key}` for an override. The audit event holds
the plugin revision, the labels and values before and after, and their
sources. Its `value_is` says of each field whether it followed a default
or was fixed in place by a save. A save that fixes an inherited value
therefore lists the field among its changes though the value is the same,
and the event's summary names it. A later plugin revision keeps saved
field values that match its declaration. A field with no compatible
override takes a compatible saved default or the manifest default.

Isolate handlers get the resolved scalar values in
`context.settings[section][field]`. For a turn, the model is the catalogue
entry selected for that turn, as reported by `swage.model()`. A delegated turn
uses its own model. A provider adapter's `request` and `reply` get the values
of the catalogue entry the round is for. A handler with no single catalogue
model, such as an adapter's `models` while an endpoint is listed, receives the
section defaults. An invocation reads the values as its handler is about to
run, and keeps them while it runs.

This package appends the selected reply and an optional note to a file
chosen in settings.

```toml
name = "reply-notes"
version = "1.0.0"
description = "Collect replies in a notes file."
script = "plugin.js"
grants = ["tools"]

[[provides.reply_controls]]
name = "save_note"
label = "Save to notes"
text_label = "Note (optional)"

[[provides.settings_sections]]
name = "notes"
label = "Reply notes"
[provides.settings_sections.fields.destination]
label = "Notes file"
default = "reply-notes.md"
```

```js
swage.provide.replyControl("save_note", async ({ content, text }, { settings }) => {
  const entry = text ? content + "\n" + text : content;
  const result = await swage.callTool("file_write", {
    path: settings.notes.destination,
    content: entry + "\n\n",
    append: true,
    justification: "Append the selected reply to the configured notes file.",
  });
  return { message: result.output };
});
```

The gateway calls the handler with the reply's `message_id`, its `content` and
the `text`; the plugin's settings arrive in its context, as for every handler.

A client reads the controls a conversation is offered, then runs one by its
`function` and the `binding` it was offered with. A script that knows the
plugin can run a control by name instead, unless packages share it.

| Endpoint | Request → Response | Errors |
|---|---|---|
| `GET /api/conversations/{id}/reply-controls` | → `controls`: each a `function` (`{plugin}/{control}`, or `reply_controls.<name>` for a shared one), a `binding` and the `control`'s declaration | 404 conversation |
| `POST /api/conversations/{id}/messages/{message_id}/reply-controls/{control_id}` | `binding` and optional `text`, with the URL-encoded `function` as `control_id` → `ReplyControlOutcome` | As below; 409 where the control is no longer the one offered |
| `POST /api/conversations/{id}/messages/{message_id}/reply-controls/{plugin}/{control}` | `InvokeReplyControlRequest` (`revision`, `text`) → `ReplyControlOutcome` (`message`, `started_reply`: `branch`, `turn_id`) | 404 conversation, message or plugin; 422 refused (not an assistant reply, text sent to a control without `text_label`, not enabled, a shared control, or the conversation's model is no longer available to a handler that needs it); 409 revision no longer serving; 500 `runtime_error` if the handler failed, was interrupted, or finished and the fresh reply it requested was refused |

A handler's `swage.callTool` runs as a call of the reply's session. It meets the
session's registry, grants, deny list, sandbox and file-location checks, the
session agent's stored definition included, as a turn's call does. No turn runs
for the action, and pressing the control answers no question. A
`reference_read` reads a stored result only of the reply's own thread.

**When a call needs your answer.** A call that needs approval, such as
`file_write` where `require_approval` lists it, or that reaches a location outside
what the session may reach, is asked about in the reply's conversation as the
action's own question. Where it is both, the one question asks for both. You
answer it as you answer a turn's question, with the same remembered scopes. It waits beside any
turn of the conversation without holding it, and is offered again whenever the
conversation reconnects. An `approval_required` event names the action
(`reply_action`, with its `invocation_id` and `message_id`) where a turn's names
`turn_id`.

**Remembered answers.** An answer already remembered for the conversation, its
topic or everywhere is taken without asking. As in a turn, an answer for a
directory never opens a protected place inside it, such as Swage's own data
directory, which is asked about itself.

**When the answer is no, or never comes.** The call runs once allowed. A decline
fails it, and so does a timer that runs out under the `reject` policy. Under the
`interrupt` policy a timer that runs out ends the whole action: the handler is
stopped where it is, even one that caught the failed call, any Python program it
is running ends with it, nothing more reaches the model, and the action is
recorded `interrupted`.

**Python programs.** The calls a `python_execute` program makes are calls of the
action, under the program's own call. Each is asked about on its own: the answer
to the `python_execute` call does not cover it. The program's time limit counts
its own running, not a call it waits on, so its question waits under its own
timer.

**What ends an action.** The action runs to its end and its outcome is
recorded even if the request that started it goes, such as when the page is
reloaded while its question waits. Stopping the gateway ends a running action
as the `interrupt` policy does, a question it waits on included, and the
gateway exits once the action's account is written. So do deleting the
conversation, removing the plugin, and switching the conversation to
a more restrictive way of running or turning on **Ask me before it changes
anything**. If an agent tightens its own conversation's permissions,
work already running there continues. If the caller stops before a call
finishes, Swage records the call as cancelled and its question expires.

The handler's returned `message` is shown beside the reply. A failure is shown
there instead.

A handler can also ask for a fresh reply, so a plugin can offer its own way
of redoing a reply. Return `fresh_reply` beside the message, with any JSON
value as its `data`:

```js
swage.provide.replyControl("redo_briefly", ({ text }) => ({
  message: "Asking again, briefly.",
  fresh_reply: {
    data: { style: "brief" },
    on_step_failure: { prepare_brief_reply: "stop" },
  },
}));
```

Once the handler has finished, the gateway sends the request the reply
answered again on a new branch, as "Ask again" does, and the conversation
opens that branch while the reply streams in. A request a hook rewrote is
sent again as the person typed it. In that turn, each of the plugin's own
hooks, slots and steps finds what the control asked for in its context as
`context.replyRequest`: the plugin's name as `plugin`, the `control`, the
`reply` the control was used on, the `text` the person typed in the
control's field, and the handler's `data`. No other plugin is handed it,
and no other turn carries it. A reply that answers no request a person
sent, such as a scheduled brief's, has nothing to ask again. While the
conversation is still answering, or holds queued messages, no reply is
started. In either case the control is shown as failed, with the handler's
message and why the reply was not started; whatever else the handler did
stands.

A control can set `fresh_reply.on_step_failure` with the IDs of added
steps the reply depends on. `"stop"` ends the reply as failed if that step
fails. `"report"` shows the failure and uses the site's usual fallback.
The gateway refuses an unknown ID or a body step before opening a branch.
The choices apply to this reply alone, under the graph revision the
gateway checks when it starts the reply. The example assumes the graph
declares an added step named `prepare_brief_reply`.

The session's audit trail records each invocation and its tool calls.

| Event | When | Write failure |
|---|---|---|
| `plugin_reply_control_started` | Before the handler runs | The handler does not run. The request returns 500. |
| `plugin_reply_control_call` | Before each tool call. A Python program's call records the program's call as its `parent_call_id`. | The call does not run. The handler receives the failure. |
| `plugin_reply_control_call_handed_over` | Before work starts when execution receives a changed call, such as a hook rewrite or normalised arguments. `admitted_as` records the change. It is `null` if the call returns to wait for a location question. | The gateway logs the write failure and the call goes on. |
| `plugin_reply_control_call_settled` | After each tool call, with its outcome and `admitted_as` if it ran as a changed call. | The call has run. The handler receives `HostUnavailableError`. |
| `plugin_reply_control_invoked` | After the handler. Records the revision, control, message and thread IDs, text, tool calls with their arguments and outcomes, and the handler's message or error. | The action's effects stand without this record. The request returns 500. |

The invocation outcome is `succeeded`, `fresh_reply_not_started` (the
handler finished and the gateway refused the fresh reply), `failed`, or
`interrupted`. When the handler asks for a fresh reply, `fresh_reply`
records its `data`, any `on_step_failure` choices, and either the new branch's `thread_id` and `turn_id` or
the reason the reply did not start in `not_started`. The audit trail
records questions against the reply the control was used on.

### The turn graph

The turn graph is a versioned declaration of which implementation fills each
slot in the turn pipeline. The gateway looks up `context_program`,
`succession`, `model_call`, `tool_dispatch`, `curator` and `judge` at fixed
points in the pipeline, in that order. A graph must declare its steps in
the same order, each slot's before steps, then its body, then its after
steps; one declared out of order is refused ("live steps must follow the
kernel's order"). A slot is filled by `builtin` (the gateway's own
implementation), `plugin` (an installed plugin that provides the slot with
`swage.provide.slot(name, handler)`), or
`workflow` (a saved workflow in the general scope, run with the step's
input as its arguments and its return value as the step's output). It also
names the hooks attached — a plugin's `swage.provide.hook(point, handler)`
at `message_inbound`, `tool_call`, `turn_start` or `turn_end`, in mode
`observe`, `rewrite` or `veto` — and the branches that shadow a live step:
a branch runs the same input beside the live step and is only recorded,
drawn per session through the experimentation location
`turn_graph.<branch>`, so experimentation off for that location keeps the
path single.

Revision 0 uses the shipped `context-program`, `succession-summariser`
and `memory-curator` plugins. The other slots use the gateway's built-in implementations.
The live path must use unique step IDs and include each required slot once.

| Slot | Required | May be filled by |
|---|---|---|
| `context_program` | Yes | Built-in or plugin |
| `succession` | No | Built-in, plugin or saved workflow |
| `model_call`, `tool_dispatch` | Yes | Built-in |
| `judge` | Yes | Your rules and answers or a plugin |
| `curator` | No | Built-in or plugin |

An isolate plugin can register `swage.provide.slot("judge", handler)`.
Its input (`JudgeRequest`) includes the session, turn and agent IDs, tool
name, arguments and `reach`, with the task and justification when available. A `location` has a path and access mode.
A `network_host` has a host and port. The handler returns a `JudgeReply`
such as `{"decision":"refuse","confident":true,"reason":"Unrelated site"}`.
The two decisions are `allow` and `refuse`. Both require a non-empty reason
and a boolean `confident`. A handler that reads a stored secret cannot
decide a request. See [Requests beyond the grants](agents-and-permissions.md#requests-beyond-the-grants).

A named plugin must be serving and provide the slot. A named workflow must
be saved in the general scope. Omitting `succession` removes that graph step.
Omitting `curator` stops every curation pass nobody asked for, as switching
the curator off in Settings does. A sweep already under way finishes the
pass it is running and starts no other. An instruction from the Memory tab
still runs.

A hook's handler receives the event and answers with what to do: `{ action:
"continue" }` (or nothing), `{ action: "veto", reason }`, or `{ action:
"rewrite", event }`, where `event` has the shape the handler received. At
`message_inbound` that is `{ content }`, the message's text, and a rewrite is
recorded as an `inbound_message_rewritten` audit event under the plugin, with
the text before and after; at `tool_call` it is `{ name, arguments }`, the call with every registered secret value masked,
and each part of a rewritten event left as it was handed over goes on to the
tool as the model wrote it. At `turn_start` it is `{ sessionId, turnId }`, and
at `turn_end` `{ sessionId, turnId, state }`, with the state `completed`,
`refused`, `incomplete`, `failed`, `cancelled` or `interrupted`. An answer of
another shape, or an action beyond the attachment's mode, is not used: the
event goes on as it was, and a `plugin_hook_answer_unused` audit event names
the plugin, the point and what was wrong. A hook whose handler cannot be
reached, throws, is terminated at a limit or is stopped with its turn also
leaves the event as it was, and a `plugin_hook_failed` audit event names the
plugin, the point, the turn and why. A Stop is recorded with when it came:
before a directly attached hook's handler started, while the handler ran, or
as it answered, in which case its answer, a rewrite or veto included, is not
applied. A hook whose tool call was stopped before the hook came to an outcome
is recorded as failed for that reason. A hook at a shared-function position is
recorded as `plugin_hook_admitted` only once its handler has run; one not run
is `plugin_hook_skipped`, with why: no package serves it in the topic, the
session's variant for it could not be chosen, its plugin was switched off, its
plugin could not be reached or reloaded, or the turn was stopped before the
handler started, while it waited for the plugin to finish another call
included.

The hooks at `turn_end` are told of every turn that ended, with the state it
ended in: one that ran to its end, one the person stopped, one an inbound hook
vetoed (each refused message of a queued batch has a turn of its own, and each
is told), and one that ended early on a failure before or after its agent ran.
A delegated child's turn is told the same way: one stopped, one dropped with
its stopped parent, and one that failed before its agent ran, an output schema
that does not compile included. A memory curation pass's turn is told once the
whole pass has settled, so a step before or after the curator that fails the
pass is reflected in the state the hook sees. Stopping a turn does not stop
its `turn_end` hooks. The hooks at `turn_end` are not told in these cases:

- A turn whose hooks were not yet resolved when it ended, and whose
  session, topic, configuration or turn graph cannot be read then.
- A turn in flight when the gateway shuts down is recorded interrupted.
  An end hook that reaches its plugin after the gateway has closed plugin
  calls is not run, and is recorded as failed with "the gateway is
  shutting down".
- A delegated child whose history could not be written before its context was
  assembled is recorded failed and tells no hook.
- A turn ended because its conversation or topic is being deleted.
- A hook whose plugin was switched off for the topic while the turn ran.

The hooks and branches in a revision follow these rules:

- Hooks must use an installed, serving plugin that provides the hook at that
  point. Attach each plugin directly at most once per point and use its
  declared mode or a narrower one (`observe`, then `rewrite`, then `veto`). A
  hook at `turn_start` or `turn_end` attaches in `observe` mode alone,
  whatever its plugin declares.
- A hook can instead name a shared function with `function` (lower-case
  letters, digits and `_`, starting with a letter, unique at its point).
  The candidates for that one position in the chain are the packages
  serving in the topic whose `variant_of` lists `hooks.<point>.<function>`
  and whose declared mode the attachment's mode accepts; a package disabled
  in the topic, or one declaring a narrower mode than the attachment's, is
  not drawn. Each session chooses one candidate under the [experimentation
  settings](agents-and-permissions.md#experimentation-controls) for that
  location. The attachment's `plugin` serves when
  experimentation is off, and its mode caps whichever package serves. A position whose
  session choice is no longer eligible in the topic is skipped, and the
  other hooks still run.
- Branches must have unique IDs. Each branch points to the live succession
  step and contains exactly one succession step, filled under the same
  rules. Its step ID must be unique across the graph. A succession
  body with before or after steps cannot have a shadow.

**Settings → Turn graph** shows the active revision and revision history, and
above them the steps and hooks installed plugins place themselves, with what
became of each. **Use this revision** puts an earlier revision back into
service. **Who does each step** at the top hands a step to an installed plugin
that provides it, or back to Swage: assembling the context, summarising
earlier messages, or tidying memories. The change is saved as a new revision
and serves from the next turn. A choice that does not validate changes
nothing, and the page says why. Nor does one made while somebody else changed
the steps, in another tab or through an agent: the page then shows what serves
now, with your choice beside the step to use or leave. A plugin that is
switched off or not running is listed as such and cannot be chosen, and one
that is on or off in some topics says in how many: where it is off, Swage does
the step itself, or for memories leaves them untidied. The API offers these
operations:

| Request | Operation |
|---|---|
| `GET /api/turn-graph` | List the active revision, the revision history, the placements serving plugins declare (`placements`) and the graph they compose with the active revision (`composed`). |
| `GET /api/turn-graph/revisions/{n}` | Read one revision. |
| `POST /api/turn-graph/revisions` | Propose a revision: the `graph`, and in `replaces` the number of the revision it was made from. Where another serves by now, the answer is 409 and nothing is recorded. A valid revision becomes active. A failed proposal is recorded with its reason. |
| `GET /api/turn-graph/diff/{from}/{to}` | Compare revisions, including step and hook order. |
| `POST /api/turn-graph/revisions/{n}/activate` | Revalidate a recorded revision before making it active. `replaces` gives the number of the revision serving when you chose, and is held to as in a proposal. A failed validation creates a failed revision and leaves the current revision active. |

Around the succession body, a revision may declare steps with
`position: "before"` or `position: "after"`. Each side runs in declaration
order. A plugin declares and registers the added step under its graph step
ID. A saved workflow receives the same input as a plugin at that position.
Before steps receive a `PluginCompletionRequest` and return that shape with
updated messages. The selected model and generation limits must match the
request. After steps receive and return `SuccessionSummary` (`{ summary }`).
An invalid or failed transform stops the pass. The same steps apply to
a summary of one stretch and to the account made from the summaries.

Every other slot but `judge` takes added steps, each a plugin or a saved
workflow:

- **Before and after `tool_dispatch`.** A before step receives the model's
  call as a `ToolCall` (`{ call_id, name, arguments }`) and returns the call
  to make, after any `tool_call` hooks. The dispatcher's permission,
  approval and argument checks then apply to the returned call as if the
  model had raised it. A before step that fails refuses the call, and the
  model reads why. An after step receives the output a tool returned
  as a `ToolResult` (`{ call_id, content, is_error }`) and returns the
  content the model reads. `is_error` is true when the tool returned an
  unsuccessful outcome. A call refused before it ran, a tool that ended in
  an error instead of returning output, and a `delegate` call never reach
  an after step. A step may not change `call_id` or `is_error`.
  An after step that fails leaves the result as the tool returned it.
- **Before and after `context_program`.** A before step receives the
  assembly's elements as a `ContextProgramInput` and returns the elements
  the context program composes, whichever body serves. It may drop,
  reorder, re-prioritise and edit elements, and write new ones. An edit
  goes in an element's `rendered_messages`; `messages` returns as given or
  is left out. A written element needs only `name` (lowercase letters,
  digits and hyphens, not a built-in name), `priority` and
  `rendered_messages`. The session values, assembly name and budget must
  return unchanged, names must be unique, and every tool round inside an
  element must be whole. An element returned as given keeps its own
  accounting. A dropped element appears in the assembly report's declared
  omissions as the step's choice. The step runs on every assembly, a
  successor's included. A step that fails, or returns something these
  rules refuse, leaves the elements as it received them.

  An after step receives the assembled messages as a
  `ContextProgramOutput` (`{ messages }`) and returns the messages the
  model call is sent. The returned messages follow the context-program
  slot's message rules. A step that fails, or returns messages a provider
  would refuse, leaves the assembled messages in place.
- **Before and after `model_call`.** A before step receives the messages each
  round is about to send as a `ModelRequest` (`{ messages }`) and returns the
  messages the round sends. A message comes back in the shape it was given,
  edited or not, or as text the step wrote (`{ role, content }`, never a tool
  result). The returned messages need at least one message and every tool
  round whole. The turn goes on from them, so an edit made on one round stays
  made on the next, which also carries that round's reply and tool results.
  The model, its limits and the tools offered stay the turn's, and the stored
  calls, results and reply are unchanged. An assistant message, in either
  shape, may carry `supplied_reasoning`: text the model is sent as the
  reasoning that led to that message, in its provider's own form, where the
  model accepts supplied reasoning (see [Reasoning a plugin
  supplies](#reasoning-a-plugin-supplies)). A step learns whether it does, and
  why, from `swage.model()`. Where the model does not, the round leaves the
  reasoning out. The message keeps it, so the next round's step receives what
  it returned. Supplied reasoning on a message that is not the assistant's, or
  beside the model's own `reasoning` on the same message, is refused: clear
  `reasoning` to supply it in its place. The inspector's provider request
  shows the reasoning as it was sent. A user message, in either shape, may
  carry `delivered: true`: it is material delivered to the agent, such as a
  delegated agent's result or a notice, and not someone's message to it. A
  message the step received keeps the mark when handed back as it came. A step
  sets it on a user message it writes that nobody sent the agent, such as
  reference material, and leaves a request unmarked. A conversation cut down
  to fit opens on an unmarked user message, kept ahead of the latest messages
  where the cut falls after it, and on a marked one only where no user message
  is unmarked. The mark is refused on a message under another role, and no
  provider is sent it. A before step runs on every round, the first included,
  after the steps after `context_program`. A turn on Codex or another
  installed program runs it once, over the context the program is handed. A
  before step that fails, or returns messages that break these rules, leaves
  the messages as it received them.

  An after step receives each round's reply as a `ModelReply` (`{ text,
  tool_calls, finish_reason }`) and returns the reply the turn goes on with:
  the text the person sees and the record keeps, and the calls that run, each
  under the session's grants and approvals as if the model had raised it. A
  step may drop, rewrite or add a call. On Codex or another installed program,
  and on a round the provider cut short, the reply comes without calls and the
  step may add none. Every call needs a tool name and an ID unique in the
  reply, and `finish_reason` may not change. While a step is served after the
  model call, a round's text is held back until the step returns. A step that
  fails, or returns a reply that breaks these rules, leaves the reply as it
  received it.
- **Before and after `curator`.** A before step receives a pass's brief
  as `CuratorInput` (`{ brief }`) and returns the brief the curator reads.
  If it fails, the pass fails and the conversation stays unread for the
  next pass. An after step receives the pass as `CuratorOutput`
  (`{ curator_session_id, turn_id, reply, entries_written }`) and returns
  the reply. A step may change only `reply`. If an after step fails, the
  curator's reply stands. Whatever fills the body, the pass is a turn of
  the curator definition, because that definition alone writes memory.

The curator slot's body receives the `CuratorInput` and returns the
`CuratorOutput`. A plugin filling it, drawn through `slot.curator` as for any
slot, runs the pass with `swage.runTurn({ message, instructions? })` under the
`run_turn` grant: the host runs the pass's one turn in the curator session, as
the curator definition, with `message` as what the curator is sent. The
definition fixes the turn's tools. The pass chooses its model before the first
step. The turn, the steps and any call to `swage.complete` that leaves the
model unnamed use that choice throughout the pass. When given, `instructions`
replace the definition's instructions for that turn alone. With none given,
the turn runs under the definition's own, the variant drawn at
`prompts.memory_curator` and recorded; with its own, no draw is recorded. The
call answers the turn as recorded, `PluginTurnReply` (`{ session_id, turn_id,
reply, tool_calls }`, each call `{ name, arguments, succeeded }` with its
arguments as recorded, every registered secret masked), from which the body
builds its `CuratorOutput`: `entries_written` is the `reference` of each
`memory_write` that succeeded, in call order. The answer's session, turn and
pages must match the host's record of the turn, or the pass fails. It also
fails where a `memory_write` failed and no later write to that entry
succeeded. A pass is one turn: a second `swage.runTurn` in the same invocation
is refused, and so is a turn that would call back into the plugin asking for
it — one whose path runs a hook or step of the same plugin, since an isolate
serves one call at a time. For the same reason the plugin's own provider
adapter refuses the turn's model calls, so the turn fails rather than waits.
Where you have switched the named curator plugin off, the curator runs no pass
there: no conversation is curated and an instruction from the Memory tab is
refused. A plugin that is on but not serving, or that ends without running the
turn, gives way to the built-in curator, which runs the turn over the brief
itself; once the turn has started, a plugin that then fails fails the pass,
and nothing runs the turn again. Each `memory_curated` audit event records
under `curator` what the revision names, what served (`builtin` or `plugin
<name>`), and why the named one did not serve, when it did not. Where the
graph has a `curator` step, the body's visit is also recorded as a
`turn_graph_step` audit event, as every step's is, whether the pass finished
or failed: what served it, the brief it was handed, and the pass it made or
why it failed, a plugin that threw or answered with a pass its turn
contradicts included. A graph that omits `curator` has no step to record, so
an instruction from the Memory tab that runs there and finishes is recorded by
its `memory_curated` event alone, and one that fails writes no such event. The
shapes are in the `plugin-isolate` schema under
`crates/swage-protocol/schema/`.

A saved workflow's workers, in a step or in any run a conversation starts, and
in every workflow such a run composes, run under that conversation's
permission preset. A workflow serving a step is cancelled when its turn is
stopped, or after 120 seconds, which counts as the step failing. Its workers'
turns, and those of every workflow it composes, run without that step, so
their own turns do not start it again. An agent such a worker delegates to
runs the whole graph, that step included, and so do the workers of a workflow
filling `succession`. Every added step is handed its input with registered
secret values masked, and each part it returns unchanged goes on with the real
value.

A plugin's step reads, with `swage.readSecret`, a secret its serving revision
is granted, as a slot body does, and each delivery is recorded. A secret it
holds no grant for is refused. A step that has read a secret cannot change
which tool calls run: before `tool_dispatch` it must hand on the call as
given, and after `model_call` it must keep the reply's calls. The value it
returns is masked like any plugin result. The `turn_graph_step` audit events
identify the captured graph revision, turn, site, step, implementation,
outcome, the input the step received and its result for every site. A step a
plugin placed carries `placed_by`, the plugin and revision that declared it. A
failed visit records the selected `failure_action`, whether a notice was
`reported`, and whether the failure `stopped` the reply. It keeps the notice
beside the internal diagnosis.

A reply's caller may select `report` or `stop` by added step ID at any
site it visits. Steps without a selection use the site rules above. A
selected step that the turn never reaches makes no difference to its
outcome. Ordinary and delegated turns use these steps. Succession steps
run only when the turn's history is eligible. Curation steps belong to
the curator's own pass. An operator calling `POST /api/memory/instructions`
can set `on_step_failure` for that pass. Its successful response includes
any `step_failure_notices`.

A notice uses the reason the step gave, with registered secrets masked. A
failure without a public reason uses a generic message. The conversation keeps
the notice with the reply. A dependency failure ends the turn as **Failed**
with that reason and preserves any work that already ran.

#### Host calls

A script reaches the gateway through these functions of `swage`. One whose
grant the manifest does not name is not defined.

| Function | Needs |
|---|---|
| `swage.log(message)`, while a call is being served | Nothing. At the top of the script it fails the load |
| `swage.progress(message)`, in a tool's handler | Nothing |
| `swage.model()` | Nothing |
| `swage.callTool(name, arguments)` | The `tools` grant |
| `swage.complete(request)` | The `model` grant |
| `swage.context(request)` | The `context` grant |
| `swage.runTurn(request)` | The `run_turn` grant |
| `swage.readSecret(name)` | A `[[secrets]]` entry, and the secret granted to it |

`swage.model()` reads the model the conversation has selected, in a slot body
(the context program's included, the memory curator's not), a step, a hook, a
reply control or a tool: `{ model, accepts_supplied_reasoning,
drops_earlier_reasoning, reads_images, supports_tools }`, the model by its
catalogue name and each answer as `{ answer, source, why }`: `source` is
`model`, `listing` or `protocol_default` (see [What a model listing
declares](#what-a-model-listing-declares)), `check` where Swage found the
answer by asking the model, or `not_known` where it asked and could not tell,
in which case `answer` is the protocol's default and not a finding; and `why`
is a sentence the plugin may show a person. The conversation's requests name
its selected model and go only to the provider configured for that model, so
where that provider fails, no other model answers in its place. Each request's
`completion` audit event names the model that served it. Like every call to
the host, `swage.model()` is refused once the invocation has read a secret, so
read the model before the secret. A provider adapter serves no one
conversation, so there it is refused with `HostCapabilityError`.

With the `model` grant, a slot body, step, hook, reply control or tool can
call `swage.complete({ messages, model?, max_tokens?, temperature? })`.
Omit `model` to use the conversation's model and provider, including a
delegated agent's. To choose another route, pass a model catalogue key or
a unique alias. Swage sends the entry's upstream model ID using its
provider's endpoint and credential. An unrecognised or ambiguous name is
refused with a reason before any request is sent. The `plugin_completion` audit
event records the resolved `model_key` and `provider_id`. When the person
stops a turn, a call a step or hook serving that turn has in flight is
withdrawn at once, so no request leaves after the Stop is accepted, and it
is recorded as interrupted. Calls a `turn_end` hook makes after the turn
has stopped go ahead.

The reply contains `{ content, model, input_tokens, output_tokens, cost,
finish_reason, provider_stop_reason? }`. The reply's `model` is the
provider-facing model ID. `finish_reason` is `length` for a reply cut at its
output limit, or `refusal` or `content_filter` when the provider refused or
filtered it. `provider_stop_reason` carries the provider's own words when
supplied.

#### What the succession and context slots are handed

The succession slot receives the summariser's request as the same input
fields, with the catalogue key in `model`. Its completions become the
compaction record's summary calls, each with its request and reply. A
completion that is cut, refused or filtered fails the pass with the reason and
the provider's words. The turn falls back as it does when the gateway's own
summary is cut. The context-program slot receives the turn's elements with
their messages in the conversation's own shape and answers with messages
handed back as given or composed afresh as `{ role, content }` text; a message
in neither shape fails the slot and the gateway's own assembly serves. Under
the `context` grant, `swage.context({ operation })` counts messages
(`count_messages`), compacts history to a budget (`compact_history`) or runs
the configured named assembly (`named_assembly`); the operations take messages
in the same two shapes. What the turn's report records of the slot is the
gateway's own account: each element as the gateway supplied it, a compaction
only where the composition carries what the compaction answered, and the named
assembly's account where the composition carries that assembly. A report the
plugin returns chooses which supplied elements it carried and what it declared
left out, and adds its warnings. Without a report, Swage matches the messages
the plugin returned to the elements it received and shows what it left out.

#### Calls a hook or step changes

A hook at `tool_call` sees the model's call before the dispatcher's gates, and
a rewritten call meets them as if the model had raised it — an approval asked
for is of the rewritten call, and the rewrite is recorded as
`tool_call_rewritten` against the call the model raised. The record holds
registered secret values masked before and after the rewrite. A rewrite that
names another tool sends the call with every registered secret value masked,
whether the hook kept it or wrote it, so no secret reaches a tool the model
did not send it to. The same holds for a step before `tool_dispatch` that
changes the call's tool, and for a call a step after `model_call` moves to
another tool or adds. However many hooks and steps a call passes through, the
tool it ends on is measured against the one the model named, not the one the
hook or step before it named. A call a hook refuses is recorded as
`tool_call_refused` under the hook's plugin, with the call's id, where the
hook is attached and its reason; the model is told the reason alone. The same
hook sees each call a `python_execute` program makes through the `swage`
module, in a delegated child's turn as well; an approval or location answer
then runs that call as the hook left it. The audit trail's settled `tool_call`
event names what ran in place of a rewritten call under `admitted_as`, and its
summary reads `tool
<raised> ran as <admitted>` when the tool changed. A plugin's own calls
through `swage.callTool`, and Python a plugin runs that way, are not hooked.
Each turn captures the active revision when it starts. Under **Turn graph**,
the context inspector shows that revision and the configured and serving
implementations for context programme and succession, with any fallback
reason. It shows whether succession was removed or did not run. The hook lists
reflect availability at turn setup. A listed tool-call hook, for example, may
have had no tool call to handle.

```toml
[[provides.slots]]
name = "succession"

[[provides.hooks]]
point = "tool_call"
mode = "veto"
```

```js
swage.provide.slot("succession", async (input) => {
  const reply = await swage.complete({
    messages: input.messages,
    model: input.model,
    max_tokens: input.max_tokens,
    temperature: input.temperature,
  });
  return { summary: reply.content };
});
swage.provide.hook("tool_call", (event) =>
  event.name === "shell" ? { action: "veto", reason: "no shells here" } : { action: "continue" });
```

#### Placements a plugin declares

A plugin's manifest can say where the plugin attaches in the turn graph, so
it runs once installed and enabled, with no revision written for it. The
`[graph]` table lists added steps, each with its step ID, slot and
position, and hooks, each with its point and mode:

```toml
[[provides.slots]]
name = "guard_calls"

[[provides.hooks]]
point = "tool_call"
mode = "rewrite"

[[graph.steps]]
id = "guard_calls"
slot = "tool_dispatch"
position = "before"

[[graph.hooks]]
point = "tool_call"
mode = "observe"
```

A step's `id` is both its graph step ID and the name the script registers
with `swage.provide.slot`, so the plugin must also provide a slot of that
name. Its `position` is `before` or `after`. A hook needs a
`[[provides.hooks]]` entry at its point whose declared mode allows the mode
asked for. A manifest that breaks either rule is refused at install. A
manifest cannot choose a slot's body. The active revision names each
body's implementation. To let a plugin serve a body in some scopes only, have
it declare `variant_of = ["slot.<slot>"]` and pin it in the
[experimentation settings](agents-and-permissions.md#experimentation-controls)
(see [Plugins](#plugins)).

The active revision stays as you wrote it. Each turn serves that revision
with the placements of every plugin enabled in the turn's topic composed
in. A plugin enabled for one topic adds its steps and hooks to that topic's
turns only, as it does its tools. The gateway composes the placements again
whenever the active revision or the installed plugins change. A placement
comes out when its plugin is disabled, when a new plugin revision drops
the declaration, and when the plugin stops serving.

Placements compose by fixed rules, so two plugins need not know of each
other:

- **Order.** Plugins are taken in name order, and each plugin's
  placements in manifest order. A placed step runs after the revision's own
  steps on the same side of its slot, and after any steps placed before it.
  A placed hook runs after the hooks already attached at its point.
- **The revision decides.** A revision that places a step with the
  declared ID and that plugin filling it takes the step over: the
  revision's position and order serve, and the declaration adds nothing.
  The same holds for a revision that attaches the plugin at the declared
  point. This is also how you change the order of placed steps. A step ID
  the revision uses for anything else, a shadow branch's step included,
  refuses the declaration.
  `declined_placements` in a revision lists plugins whose placements that
  revision does not take, so their steps and hooks run only where the
  revision places them itself.
- **Validation.** Each placement must pass the rules a proposed revision
  does. The graph with the placement added must validate, or the placement
  is refused with the validator's reason and the others compose without
  it. A step around a slot the revision has removed is refused, and so is
  a step whose ID another plugin's placement already took.

`GET /api/turn-graph` lists each placement in `placements`: the plugin and
revision that declared it (`source`), what it places, its outcome
(`placed`, `taken_by_revision`, `declined`, or `refused` with a `reason`)
and when that outcome was first reached (`since`). `composed` is the active
revision with every placed step and hook added, each marked `placed_by`. A
revision that carries `placed_by` itself is refused, because only the
gateway marks placements. Each change to the placements is one
`turn_graph_placements_changed` audit event. The event records every
placement with its source and outcome, those that changed, and those
withdrawn. The diff between two revisions lists the plugins one declines
and the other takes (`placements_declined`, `placements_readmitted`).
