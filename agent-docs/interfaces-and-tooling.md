---
description: Provider setup and credentials, protocol selection, Settings, turn inspection, conversations, surfaces, devices, email, gateway lifecycle, recovery exports, API reference, voice, administrator commands, tools and plugins
---

# Interfaces and tooling

CLI examples assume `swage` is on `PATH`; see the build and `PATH` steps in
the README's quick start (`README.md` at the root of the source
repository).

## Access gate beyond loopback

`crates/swage-gateway/src/access_gate.rs` is an axum layer on every `/api/`
route. It applies only when the bound host is not loopback, and admits a
request that comes from the gateway's own machine or presents the token: `Authorization: Bearer`,
`X-Swage-Token`, the `swage_token` cookie, or `token` in a WebSocket
upgrade's query. `/api/health`, `/api/access`, `/api/pair` and the device
link `/api/devices/connect` (authenticated by the device's shared token in
its hello frame) are ungated; assets outside `/api/` are never gated.
`AccessGate::is_own_machine` takes a loopback peer as the machine's own, and,
where the gateway is bound to one specific address, a peer at any address one
of the machine's interfaces holds (`swage_provider::own_addresses`, which reads
them with or without a netlink socket; none where they cannot be read): source
rewriting such as Docker's masquerade rule makes a connection to a bridge's own
address arrive from another of them. Under a wildcard binding only loopback
counts.

- The token is `gateway-token` in the data root, created `0600` at startup
  when absent.
- `POST /api/pair/codes` issues a ten-minute one-time code to the
  gateway's own machine only (`swage gateway pair`); `POST /api/pair`
  redeems it for the token, also set as a 400-day `HttpOnly` cookie.
- Clients remember the token per gateway origin: `swage-client`'s
  `pairing.rs` (`$SWAGE_HOME/client-pairings.json`) for `swage run`,
  `desktop/src/pairing.mjs` (`gateway-pairings.json` in the Electron
  profile) for the desktop shell; the web UI shows `PairingDialog.svelte`
  when a request is refused with `unauthorised`.
- `[server] access` (`token`, `warn`, `off`) is read per request from the
  active configuration, so a change from Settings → Security applies at
  once. `swage run --pairing-code` pairs whenever the gate applies, warn
  included.

Settings → Security (`security_settings.rs`, `GET`/`PUT
/api/settings/security` and `/api/topics/{id}/settings/security`) reads
and writes `sandbox_enabled`, `sandbox_network`, `local_sockets`,
`egress_hosts`, `browser_hosts` (`tools.browser.allow_hosts`),
`require_approval`, `waits_for_yes` (the names of resources that need the
person's permission), `permission_preset` (the preset for new sessions),
`ask_before_changes` (whether they also ask before each change) and,
for the install only, `access_gate` (a topic request carrying it is
refused). In `SaveSecuritySettingsRequest` an absent field keeps the stored
override and `null` clears it so the scope beneath decides. A topic whose
file sets `permission_preset` takes `ask_before_changes` from that file alone
(`swage_config::merge::ask_before_changes`), so a topic save that newly sets a
preset, or sends `ask_before_changes: null` beside one, writes
`ask_before_changes = true` where the install asks. A `local_sockets`,
`egress_hosts` or `browser_hosts` entry that could never name a socket or a
host is refused.

For list edits, `GET` the same scope first. In the `PUT` body, copy each
list you change (`local_sockets`, `egress_hosts`, `browser_hosts`,
`require_approval`, `waits_for_yes`) into `list_baseline` under its own name,
exactly as it appears in `overrides` (even `[]`) or, where that field is
absent, in `effective`. Send the edited array at the top level, preserving
unchanged approval fields including
`timeout` and `timeout_policy`, or send `null` there to reset the override.
Swage applies the differences separately to the running installation and
its file, which can hold changes waiting for a restart. A conflict (409)
stops the whole save. Read again and rebuild the edit and baseline from
the fresh response. Where that would undo another edit, ask which to keep
before saving.

HTTP clients can deliberately replace a whole list by supplying it without
a baseline. The [`security_settings` tool](agents-and-permissions.md#editing-security-lists)
requires a baseline for every list edit and reset.

Where `waits_for_yes` applies, a `site:<host>` entry requires the person's
permission for the browser, `url_fetch` and proxied commands, even if
`browser_hosts` or `egress_hosts` includes the site. Swage cannot enforce
this restriction on commands with `sandbox_network` set to `open`.

Both routes return a `SecuritySettingsResponse` with the following fields.

- `scope` identifies the installation or topic.
- `available_tools` lists tool and bundle names for approval rules. A bundle
  rule applies to its member tools. A save refuses a blank name but accepts
  names outside the list.
- `effective` (`EffectiveSecurityChecks`) gives the settings in force,
  including two read-only fields. `questions_skipped` is true when
  `dangerously_skip_permissions` is set for the scope or the gateway.
  `environment_passthrough` lists the gateway variables passed to commands.
- `overrides` holds the scope's own saved settings.
- `relaxed` names each check below its shipped default and the scope that
  relaxed it.

An allowed local socket is one (`local_sockets`, where the sandbox is on), and
so is a variable of the gateway's environment passed to commands
(`command_environment`). A save that changes the scope's overrides writes one
`configuration_change` audit event (`entity_kind` `security_settings`,
`action` `save_security_settings`) whose `prior_state` and `new_state` are the
readings before and after, and whose summary names how each check moved:
`relaxed`, `relaxed further`, `relaxed differently`, `partly restored`,
`restored`, or, for the approval list, `tightened`; for the socket, host and
variable lists it names the entries that joined and left. A save that changes
nothing records nothing. A hand edit of the install's `config.toml` is
recorded when the gateway next starts; a hand edit of a topic's or agent's
file is recorded when the first turn or reply action builds its tools under it
(`action` `read_security_settings_file`), as described under *Sandbox
configuration* in [agents-and-permissions](agents-and-permissions.md).

## Requests from another site's page

`crates/swage-gateway/src/same_origin.rs` checks a request with `Origin` if
it upgrades to WebSocket or uses a method other than `GET`, `HEAD` or
`OPTIONS`. It first accepts the gateway page's markers below. Otherwise it
accepts `Sec-Fetch-Site: same-origin` or `Sec-Fetch-Site: none`. If
`Sec-Fetch-Site` is absent, the authority of `Origin` must match `Host` (or
the request authority) or `X-Forwarded-Host`. A failed check returns 403.

A route that can change anything therefore takes another method than `GET`.
A browser sends a `GET` for another site's image or link with no `Origin`,
and to a plain-HTTP network address with no `Sec-Fetch-Site` either, so the
check could not refuse one. `Route::effect` in `swage-protocol`'s `routes.rs`
reads every `GET` as changing nothing; `READS_UNDER_ANOTHER_METHOD` there
names the routes that only read under `POST`.

- A socket presents this run's page token as `page_token` in its query. The
  token is made at each gateway start, kept in memory (`page_token.rs`), and
  issued at `GET /api/page-token` with no CORS header, so only the gateway's
  own page can read it. The web UI's sockets get their address from
  `frontend/src/lib/api/gateway-socket.ts`, which reads the token afresh for
  each attempt.
- Any other changing request carries the `x-swage-page-request` header
  (`PAGE_REQUEST_HEADER` in `swage-protocol`'s `page_token.rs`). Another
  site's page cannot send it without a CORS preflight, and the gateway
  answers none. The generated client's `gatewayRequestInit` adds the header
  on methods other than `GET`. Some reads call `fetch` directly.

A proxy in front of the gateway must pass `Origin`, `Sec-Fetch-Site`, the
`page_token` query and the header through unchanged. Pairing admission uses
the socket peer address from `ConnectInfo<SocketAddr>`. A proxy that connects
from loopback, or from any address of the machine when the gateway is bound
to one, is exempt from pairing on every forwarded request. Enforce downstream access at that proxy.

## Outbound TLS

Every HTTPS and secure WebSocket connection the `swage` binary opens (provider
calls, model listings, the fetch and search tools, channels, deliveries,
webhooks, `swage run` and a device's link to its gateway) first offers:

| What | Order |
|---|---|
| Versions | TLS 1.2 and 1.3 |
| Key exchange groups | X25519MLKEM768, SECP256R1MLKEM768, MLKEM1024, MLKEM768, P-384, P-521, X25519, P-256 |
| First key share | X25519MLKEM768 alone, on every connection, whatever the peer chose last time; a TLS 1.3 peer without ML-KEM costs one extra round trip |
| Signature schemes | ML-DSA, then ECDSA P-384 and P-521, then the rest |
| Cipher suites | AEAD suites only, SHA-384 before SHA-256 |

- A server that fails that handshake as an old one does is dialled again and
  offered older algorithms after the ones above. Each later connection starts
  again at the first offer.

| Server's best | Result |
|---|---|
| TLS 1.0 or 1.1; RSA or finite-field DHE key exchange; an AES-CCM or CBC suite (AES or 3DES); a SHA-1 signature; an RSASSA-PSS key; RSA keys from 1024 bits; DH keys from 1008 bits | Connects with nothing set |
| RC4 and other suites no current system enables; RSA keys under 1024 bits; DH keys under 1008 bits where the server has no other key exchange; curves other than P-256, P-384, P-521, Curve25519 and Curve448; DSA; MD5 | Refused before any request is sent, naming what the server offers, unless `connections.old_servers` names it |
| SSL 3.0 or older; single DES, export, unencrypted or anonymous suites | Refused always |

- `connections.old_servers` (**Settings → Tools → Old servers**, or
  `[connections] old_servers` in `config.toml`) is a list of `host` or
  `host:port`, port 443 where none is given, global only. A save applies to the
  next connection; removing an entry closes the connections that needed it.
  `swage run` and `swage device connect` read the list from the `config.toml`
  of the machine they run on; `swage device connect` follows changes to it
  while it runs.
- An old server's certificate is checked against the same roots, for its host
  and its dates. Someone on the network between can read or change what is sent
  to a server that connects only by `old_servers`.
- Every handshake offers TLS 1.3 and 1.2 beside anything older, so interfering
  with one never brings a server to an older version than its newest, nor to a
  weaker suite, unless the server itself prefers an old suite to a stronger
  one it also has.
- A peer's certificate is checked against the machine's certificate store.
  Where that store cannot be read, HTTPS and `wss` connections cannot be
  made, nor can a delivery to a webhook target at any address; other plain
  HTTP and `ws` ones still can.
- The command line's and a device's connection to a gateway follows no
  redirect.

These connections use their own TLS instead:

- The desktop shell's connection to a gateway is Chromium's, inside
  Electron.
- Processes Swage spawns use their own TLS: git (including clones and
  pushes through the credential helper), the Codex app server
  (`swage-codex`), Antigravity and Claude Code, the Chromium that chromiumoxide drives for browser
  tools, shell and Python commands, and plugin processes.

From a source checkout, one recipe checks what a data root holds, without
writing to it:

| Command | Does | Exit |
|---|---|---|
| `just data-root-algorithms <data root>` | Names the algorithm of each hash and key Swage keeps in the data root to protect something, and how it was read | 0 when every algorithm it read is allowed: SHA-384 or SHA-512 for a hash, post-quantum, P-384 or P-521 for a public-key algorithm Swage chose. Digests, files and keys it could not read are listed and counted in the last line without failing it, so 0 with an unread count above zero does not cover the whole data root; the operator's own keys under `secrets` never fail it. 1 when one it read is not allowed; 2 when the data root cannot be read |

## What Settings offers as choices

A setting that names something the installation holds is picked from a list
in place of typed as an exact name. `GET /api/settings/choices`
(`settings/choices.rs`, `SettingsChoicesResponse` in
`swage-protocol/src/client/settings_choices.rs`) returns every
`SettingsCatalogue` as the gateway stands when asked. Each `SettingsChoice`
has the `value` the setting holds and, where there is one, a `label` to show
in its place, a `description` and a `group` heading:

| Catalogue | Offers | Read from |
|---|---|---|
| `tool` | Every tool an agent can be offered, with the opening sentence of the description an agent is given | Active registry sorted by name under `Built in`, then serving plugins' tools grouped by name |
| `offered_model` | Switched-on model keys, under their provider | `models.entries` |
| `completion_model` | Those of them a plugin completion can use | The same, less providers that run an installed program |
| `context_assembly` | `default` and every `assemblies/<name>.js`, saying which scopes keep it | The installation's directory, each topic's and each of their agents' |
| `voice_provider` | Providers whose protocol has the audio API | `providers.entries` |
| `voice_model` | The voice provider's listed model ids, those that answer no chat first | The provider's saved listing |
| `image_reference_scheme` | `https`, `data` and `http` | A fixed list |

A catalogue lists what is known and limits nothing for Swage's own settings:
each still takes a value its catalogue lacks, such as `*`, a deny pattern or a
model no listing names, and is validated as before. `x-settings-offers` in the
runtime settings schema names the catalogue of a setting that has one. A
plugin's settings field names its catalogue in `selector` and is limited to it
(see [Reply controls and plugin
settings](#reply-controls-and-plugin-settings)).

Renaming a bundle in Settings renames it in `tools.allow` and `tools.deny` as
well. Where the old name is also a tool's name or holds `*`, `?` or `[`, the
old entry stays beside the new one. The page neither renames nor removes a
bundle that an entry of `tools.require_approval` names: Security saves that
list by its own route, so the entry would keep the old name, which
`expanded_permissions` (`turn/workspace.rs`) no longer finds among the
bundles, and the bundle's tools would run without their gate. A bundle's new
name is taken when its field is left, and counts as unsaved until then.

A save of the settings carries every `allow` and `deny` rule that names a
renamed bundle along with it (`settings/tool_rules.rs`). Only the resulting
`tools.bundles` is sent, so a rename is read from it: one name gone and one
new name with exactly its tools. The rules of the topics' and agents'
`config.toml` and the `deny` of agent and task definitions name both bundles
before the settings are written and the new one alone afterwards, so a save
that stops at any point leaves every tool allowed or withheld as it was. Each
changed file or definition is recorded as its own `configuration_change`, and
`rules_renamed` in the `SettingsResponse` lists them. A `deny` rule that
already held the new name, while it stood for nothing, takes hold with the
save, and `rules_taking_hold` lists where. A save under which any other rule
would cover other tools is refused with 422 and changes nothing; the message
names every such rule and what to write in each.

## Settings memory view

Settings has a **Memory** tab that lists every memory page — general and
per-topic — and lets the operator read any page in full. A chat box on the
tab changes memory by sending an instruction to the platform's curator; the
curator's reply and every page it changed (returned whole) are shown in the
same view.

`memory.curator` (Settings → Tools → Memory curator) switches the curator off:
off, it runs no idle pass, and an instruction from the Memory tab still runs.
The curator slot's named plugin switched off for a scope stops both there
(`curator_switched_off_in`); the built-in does not stand in.
`memory.curator_idle_minutes` sets the quiet time before an idle pass. The
sweep (`curate_due_sessions` in `memory_curation.rs`) runs at start and 60
seconds after each sweep ends, and begins at most `PASSES_PER_SWEEP` (3)
passes, in sequence, latest-spoken conversation first; a failed pass counts.
Archived conversations are not swept. A pass over a conversation runs on the
model that conversation's next turn would run on, read afresh for each pass
(`pass_model`, `ModelFrom::Conversation`), with the entry, endpoint and
generation settings the conversation's configuration gives it; a model that
turn would be refused for fails the pass, never replaced by another. Where the
curator's agent file names a model (`models.default`), a pass runs on that
(`ModelFrom::AgentConfiguration`); a topic's or the installation's default
does not count as one. An instruction follows no conversation and runs on the
curator's resolved configuration. The steps around the pass and the hooks at
its `turn_end` read the same model. Every pass ignores the curator session's
`selected_model_id` and pins none. A failed pass keeps `memory_curation_retry`
`{failures, not_before}` in the attended session's metadata: 5 minutes,
doubling, at most 6 hours; a completed or stopped pass removes it. A pass the
person stops records `memory_curation_stopped` there, from thread id to the
last message position it was given: the thread gets no further pass until it
holds a later message, and the next completed pass takes in the stretch that
was stopped.

Three API routes support this:

| Route | Method | Purpose |
|---|---|---|
| `/api/memory/pages?topic_id=` | GET | List every page in one scope (`MemoryPageListResponse`: `scope`, `pages[]` each with `reference` and `summary`) |
| `/api/memory/page?reference=&topic_id=` | GET | Read one page whole (`MemoryPageResponse`: `reference`, `summary`, `body`) |
| `/api/memory/instructions` | POST | Instruct the curator (`MemoryInstructionRequest`: `scope`, `instruction`, optional `on_step_failure`) → `MemoryInstructionResponse`: `reply`, optional `step_failure_notices[]`, `pages_changed[]` (each a `MemoryPageResponse`), `curator_session_id`, `turn_id` |

All three routes are in the client route manifest. The scope selector
(`MemoryScopeSelector`) is `General` or `Topic { topic_id }`: absent
`topic_id` addresses the general memory. The curator is the only way a page
changes from Settings — there is no direct page-editing endpoint.

The curator's notices (from its background curation) link to the page they
name: the Settings route
`/settings/memory?scope=<general|topic_id>&reference=<ref>` opens the
Memory tab with that page selected. The `scope` parameter identifies
whether the page belongs to the general memory or a specific topic;
a reference alone does not identify a page across scopes.

The curator cites a fact's source as `(conversation <uuid>, message <n>)`
for a message on the conversation's root thread and as
`(conversation <uuid>, branch <thread-uuid>, message <n>)` for a message on
a branch, `<n>` being the message's `position` and `<thread-uuid>` the
branch's thread id (`transcript_brief` in `memory_curation.rs`). The Memory
tab renders each citation in a page body as a link: to
`/conversations/<uuid>?branch=main#message-<n>` for the root thread, and to
`/conversations/<uuid>?branch=<thread-uuid>#branch-<thread-uuid>-message-<n>`
for a branch. The conversation view opens the thread `?branch=` names
(`main` is the root thread), and where the address has no `?branch=`, the
thread `most_recent_thread_id` names, or the root thread for an address
that carries a `#message-<n>` fragment (`threadNamedBy` in `router.ts`). It
writes the thread into its own address once a branch is shown or a thread
is chosen (`shownThreadPath`), and by the same rule (`addressedThread`)
into the surface links its replies carry and into an address it is sent to
that names no thread. It gives
each message of the active thread the id `message-<position>` on the root
thread and `branch-<thread-uuid>-message-<position>` on a branch, scrolls a
fragment's message into view on load and outlines it. An instruction pass
(`instruction_brief`) tells the curator to cite a fact the instruction
states as `(settings instruction, YYYY-MM-DD)`, the UTC date the pass was
given; `MemoryPanel.svelte` matches conversation citations only, so that
one stays text.

## The record

The **Record** view of the Activity page reads `GET /api/operator/history`
(`OperatorHistoryResponse`) and the filterable audit record (`GET
/api/operator/audit-events`). Its **Model calls** view (`ModelCalls.svelte`,
addressed as `/activity?calls=<session id>` or `?calls=none`) reads `GET
/api/operator/model-calls` (`crates/swage-gateway/src/model_calls.rs`), which
lists the calls recorded as `completion` events, as `ModelCallListResponse`:
with `session_id`, those of the session and of everything its work set going
(delegations, memory passes, the workers of its workflow runs, the runs of
schedules it had made, and turns it caused in other conversations), and
without it those whose event has no session. A caller names what a call is for
with `swage_provider::attribution::made_for`; `RecordingProvider` writes it as
the event's `purpose`, and a call made outside a session is recorded under the
first of the sessions that caused it (`MadeFor::causing_sessions`) that is
still stored. Each of the others has a `model_call_cause` event and lists the
call too. The list reads none of an event: what it shows of a call is written
beside the event, in the same transaction, as a row of `model_calls`
(`AuditStore::record_model_call`), so a page and its totals cost the same
whatever the calls were sent. A turn run in an installed program
(`installed_program/`) writes no `completion` event, so its calls are not
listed (what it tells of each one is kept by
`model_calls::record_program_call`); `turn/runtime_launch.rs` records each such turn as an
`installed_program_turn` event, and the response's `program_turns` gives, by
program, how many turns the list covers and what the program reported of their
calls (`AuditStore::list_program_turn_calls`: the calls, their input and their
cache counts from the turns' rows in `prompt_cache_observations` that hold a
usage, and the output from each turn's own count where its input count is that
of those rows, with `output_turns` saying how many turns that is). The audit
API returns complete JSON metadata, including inline data URLs. Every Rust
audit writer goes through `insert_audit_event_at`
(`crates/swage-storage/src/sqlite/audit.rs`), directly with the time of the
change it records or through `insert_audit_event`, which stamps the current
time. The writer masks registered secrets and then shares base64 data URL
payloads of at least 4 KiB by SHA-256 digest (`audit_payloads`), recording
each reference's position and masked media type (`audit_payload_refs`) in the
same transaction. It keeps an event inline instead when taking a body out
would leave text the column's masking trigger would change. The schema's
triggers (tool-call settlement and delivery included) insert into
`audit_events` directly and stay inline whatever their size; the column's
masking trigger covers them. Deleting a session removes the events and
`model_calls` rows filed under it, save that a call another session also
caused (a `model_call_cause` event there) moves to that session; an event
filed under no session stays (see [Configuration in
conversation](agents-and-permissions.md#configuration-in-conversation)). The
store removes a payload when its last event reference is deleted. Archiving a
session retains its events.

A configuration change names each setting it altered (`changes`, a list of
`SettingChange`: the setting's `path` in the entity's recorded state, its
`label` in the settings surface's words, and its `prior` and `new` value)
beside the whole prior and new state of the named entity. The gateway
derives the list from the two states when it records the change
(`config_change.rs`), so a mutation surface supplies only the states. The
labels come from the tables in `swage_protocol::client::settings_labels`,
which the Settings forms read through their generated projection
(`frontend/src/lib/protocol/settings-labels.ts`): a form and a record
call a setting by the same words. A setting of one provider or model is
named under it ("Models › local:fast › Default effort"). The pane shows
each named setting with its prior and new value in a table, and keeps the
whole prior and new objects collapsed beneath each entry.

The pane also shows variant selections (location, variant, reason, session,
turn) and assembly decisions.

`GET /api/operator/runs` lists runs as `RunSummary` (`kind` beside the
flattened `RunRecord`: `id`, `status`, `title`, `session_id`, `topic_id`,
`started_at`, `updated_at`, `completed_at`). `GET
/api/operator/runs/{kind}/{id}`, `kind` one of `user_turn`, `delegated_turn`
and `schedule_run`, answers `RunDetailResponse`, tagged by `kind` at the top
level: `{ kind, run, detail }`, where `detail` is a `TurnRunDetail` for either
turn kind and a `ScheduleRunDetail` for a schedule run, and holds that kind's
fields only (`swage-protocol/src/hosting.rs`). A turn is `delegated_turn`
exactly when it has a parent turn; asking for it under the other turn kind
answers `404`.

`GET /api/operator/usage` adds up tokens and cost for what its query names:
`session_id`, `schedule_id`, or `run_kind` with `run_id`. The answer's
`session` and `schedule` are each a `UsageAggregate` (`run_count`,
`input_tokens`, `output_tokens`, `cost_microcents`) and `run` is a `RunUsage`.
A total is null where any part of it is unknown, and the matching `known_`
field then gives what is known.

Two event families record what the gateway paid for and ran. A `tool_call`
event is written by storage triggers (`trg_tool_calls_*_audit` in
`swage-storage/src/sqlite/schema.sql`) when a `tool_calls` row's status is
set, carrying the tool, status, arguments, result and duration, attributed to
the turn's session. A `completion` event is written by `RecordingProvider`
(`crates/swage-gateway/src/completion_record.rs`), which
`startup::create_provider` wraps around each model's adapter beneath its
retry, so each attempt is recorded under the model that served it: one event
per request, so a request the endpoint refused and the one the adapter
corrected and sent again are two. It carries `sent` (`false` for a call
stopped before anything went out), the model, `max_tokens`, `finish_reason`,
an `outcome` (`cut off at its length limit`, `interrupted` for a stream
dropped before it ended, `failed`, …), tokens, cost, the call's `prompt_cache`
account (see [Prompt cache](#prompt-cache)), the request it sent (`request`:
the one its adapter built, or the one a wrapper that replaced the body or an
adapter that prepares its body as it sends stated; absent where the request
never left) and the returned content, reasoning and tool calls, masked of
registered secret values. Its session and turn come from
`swage_provider::attribution::COMPLETION_ATTRIBUTION`, which
`Agent::process_turn_streaming` sets around each turn. An off-turn plugin
completion can carry a session ID with no turn ID.

A call's cost is the provider's own figure where it gave one. Otherwise its
tokens are priced from `[pricing.models.<model>]` in the installation's
`config.toml`, which has no control in Settings: `input_price_per_mtok`,
`output_price_per_mtok`, `cache_read_price_per_mtok`,
`cache_write_price_per_mtok` and `cache_write_long_price_per_mtok`, in
microcents for a million tokens. `<model>` must equal the model recorded on
the call, which is the one the provider answered with. A cache price that
differs from the input price leaves the call without a cost where the provider
did not report the count it needs. **Output** shows tool results and
completion content or tool calls, when present. A completion error appears in
a separate **Error** paragraph.

### Schedule scripts

To request approval for the scheduled agent’s `sudo` calls, see
[`administrator_commands`](#administrator-commands).

A schedule's `script` (`ScheduleScript`: `command`, `then` one of
`wake_agent` and `deliver_output`, optional `timeout_secs` and `needs`) runs in `run_body`
(`crates/swage-gateway/src/schedule.rs`) after the session policy is
validated and before the gate. `schedule/script.rs` decides what it came to
(`ScriptResult`), and `turn/unattended_command.rs` runs it: one `shell` call
through the dispatcher an unattended execution of the schedule's agent gets,
so its workspace, permissions, hooks and sandbox are resolved where that
agent's turns resolve them, with the answers remembered for the schedule. The
call is reviewed as that turn's calls are: where it would need a yes nobody has
given, the script does not run and `problem` says which name to put in
`runs_need`. `needs` names what the script uses that its agent lacks, as a
call's `needs` does, and goes with the `shell` call: `TurnAccess::obtain`
settles each before the script starts and records it against the
`schedule_run`. The `schedule` tool takes them as `script_needs`. With no
workspace, a
`fresh` schedule's script works in the managed folder named by the schedule's
id, and the session it opens in the one named by its own.

Exit status 0 with a last output line of `{"wakeAgent": false}` is
`nothing_to_do` (run `skipped`, `skip_reason` `script`) for either `then`; a
line whose object has other keys is ordinary output. Any other exit
status 0 is `wake_agent`, or `done` for `deliver_output`. Everything else is
`failed`, except `stopped`, for a script ended by hand, by the gateway
stopping, by its schedule being deleted or by its session's permissions
narrowing. `failed` fails the run and `stopped` ends it as `stopped`. A script
whose schedule was deleted while it ran sends nothing and wakes nobody.

`POST /api/schedules/{id}/script/stop` ends the script the schedule is running
through `AppState.running_scripts`, answers `202` with the run, and refuses
with `validation_error` where none is running. The `script_ended` event's
`stopped_by` names who asked: `user` or an agent's id.

The value of a stored secret in `command` is refused on create and update
(`refuse_stored_secret`), since the store would mask it. A run's record masks
one that was stored after the script was saved.

The check (`run_gate_check`) is given the topic's workflow endings that no
earlier check of the schedule has decided on. They are acknowledged once its
decision is recorded, so one that fails, gives an answer that cannot be read or
is cut off by a restart leaves them for the next. Each text it is given is
masked before it is cut and written into the prompt.

A script's two streams come back from `shell` as one text (`split_streams` in
`tool/program_output.rs`). `stdout_lines_starting_stderr` in the result,
present only where it is not nought, says how many lines of ordinary output
begin with the label that marks the errors. Only standard output is given to
the agent, sent, or read for `wakeAgent`. The two streams share the shell's
`max_output_bytes`, and what is over it is cut from the middle, with a line
saying so.

`validation_error` refuses a `command` that is empty, over 100,000 bytes or
holds a NUL; a `timeout_secs` outside 1 to 3600 (absent, the agent's shell
limit holds); and `deliver_output` together with a gate.

Run supervision marks an unfinished run `stuck` five minutes after script
completion, or five minutes after run creation without a script. While the
script runs, the threshold is `timeout_secs` plus five minutes from script
start. Without `timeout_secs` it is 65 minutes regardless of the shell limit.

`schedule_runs.script_json` holds a `ScriptRun`, written as the script
starts and again as it ends; the run stays `pending` in between.
`recover_incomplete_schedule_runs` marks one the process went down with as
`stopped`. An ending also writes a `script_ended` audit event on the
`schedule_run`. `Schedule.last_script_run` is the newest of them, its output
cut to an opening. A failure notice goes to the schedule's delivery targets
once, until the script works again. `schedule_notices_sent` keeps a record
for each unresolved problem (`ScheduleTrouble`), independent of which runs
are still kept.

### A schedule whose agent is gone

`refuse_missing_agent` (`schedule.rs`) looks for the agent a run would use as the
run begins and again after its gate. Where no agent has that id, or the
schedule ran as a topic's own agent that was deleted while a global one has the
same id (`requires_topic_agent`), the run fails before a session opens, with an `error_message` that names the agent and what to
do, and the delivery targets are told once (`ScheduleTrouble::AgentMissing`).
Creating a schedule for an agent that does not exist answers `validation_error`.
`Schedule.agent_missing` says so on a list, including for a finished one-off
that can be run again. Deleting an agent definition answers with
`schedules_without_agent`, the schedules that ran as it; the
`agent_definition` tool gives them as `schedules_that_no_longer_run`.

### Prompt cache

What each request asks of the provider's prompt cache, by protocol:

| Protocol | Request |
|---|---|
| `anthropic` | `cache_control` `{type: "ephemeral", ttl: "1h"}` on the system prompt, the message before the latest reply and the last message |
| `openrouter` | The same breakpoints for every model but `google/gemini…`: `ttl` `1h` for Claude models, plain `ephemeral` for others. `prompt_cache_key` for every model |
| `openai-responses` | `prompt_cache_key` |
| `openai` | Over Responses, as `openai-responses`. Over Chat Completions, `prompt_cache_key` where the endpoint's host is `api.openai.com`, and nothing for any other |
| `google` | Nothing |

`prompt_cache_key` is the session id; a call outside a session sends none.

A `completion` event's `prompt_cache` metadata holds `verdict`,
`read_tokens`, `written_tokens`, `written_for_longer_tokens`, `changed_at`,
`wait_ms`, `expected_tokens` and `stated_lifetime_seconds`; it is null for a
call that failed having reported no usage, and the report below leaves such a
call out of every count. Any other call's account is also kept, in the same
transaction, in `prompt_cache_observations`, which
`GET /api/operator/prompt-cache?days=`
(`days` a whole number, default 30) sums into `PromptCacheRecordResponse`
`{since, models}`. Each of `models` is one provider and model: `calls`,
`input_tokens`, `cache_read_tokens`, `cache_write_tokens`,
`cache_write_long_tokens`, `verdicts` (`{verdict, calls}`), `changes`
(`{changed_at, calls}`), `longest_wait_served_seconds`,
`shortest_wait_missed_seconds` and `stated_lifetime_seconds`.

| `verdict` | Meaning |
|---|---|
| `served` | The cache served `expected_tokens`, short by no more than a tenth or 128 tokens, whichever is larger; or, where that is null, anything |
| `partly_served` | It served something, but less than that |
| `missed` | It served nothing, within any lifetime the provider stated |
| `lapsed` | It served nothing, past the stated lifetime |
| `changed` | The request differs, before its own last part, from the closest earlier request the provider may hold; `changed_at` is the first part that differs: `tools`, `system`, `settings` or `message <n>` from 0. Decided before the verdicts above, so it stands even where the cache served a shorter earlier request whole |
| `nothing_to_read` | It served nothing and no earlier request is known to have left anything to read |
| `unreported` | The provider said nothing of its cache |

`expected_tokens` is the most that any earlier request this one extends whole
is known to have left in the cache or, where none is known to have left any,
the largest input among them. It is null with no such request to compare, and
for `changed`. A request that differs only in its own last part, as a branch
does, is not `changed`: it is judged against the longest request it extends.

A call is judged against earlier requests of the same conversation, provider
and model held in memory (`crates/swage-gateway/src/prompt_cache.rs`: the
latest 64 per conversation, 128 conversations). A gateway restart forgets
them, so the next call is judged on its own report: `served` if the cache
served anything, `nothing_to_read` if it reported serving nothing, and
`unreported` if it said nothing.

## Turn context inspector

Each assistant message with a `turn_id` has a **Turn context** button, and so
has the last message of an ended turn that has no reply. It opens
`TurnContextInspector.svelte`, which reads `GET /api/turns/{id}/context`.

The endpoint reads the turn's report through
`ContextSnapshotStore::get_snapshot`, which puts it together from two tables:
`context_snapshots` holds the report as it was assembled, and
`context_report_entries` holds one row for each entry its lists have gained or
changed since (`provider_attempts`, `compaction_applied`, and
`provider_visible`'s `requests`, `responses` and `reasoning`). A running turn
writes only the entries that changed (`TurnReport` in the gateway,
`ContextSnapshotStore::update_snapshot`), so recording a request costs what
that request does however long the turn has been. Read a report through the
store, never from `report_json` alone: a large text is held as shared parts in
`record_documents`. The endpoint returns
`TurnContextResponse`: `turn_id`, `report`, `running`, `changes` (left out when
empty), `execution_isolation` and the turn's cost. `cost_microcents` is absent until the cost is settled or
where a call's cost is unknown, `known_cost_microcents` is the least the turn
cost, and `cost_pending` is true while more calls may still come. A 404 means
no snapshot exists for that turn. The handler reads turn state before the
snapshot. When `running` or `cost_pending` is true, the inspector refetches
after two seconds. It fetches once more after a turn first seen running
reports `running: false`, to pick up final record writes.

The inspector panel displays:

| Section | Shown when | Content |
|---|---|---|
| Summary | Always | Assembly name, or `turn_graph.context_program.served` where a plugin composed the context, request total tokens, element count, duration |
| Effective request | A model, effort, attempt or budget is recorded, or the turn has ended | The turn's cost once it has ended; selected model and provider, serving attempt and endpoint, `provider_visible.effort` (requested, sent control, note), `budget`, `budget_remaining` |
| Provider requests | Full requests are recorded | Each round's request, destination and divergences |
| Provider attempts | `provider_attempts` is non-empty | Each attempt's error, endpoint and request |
| Tool settings | Always | Sandbox status (`TurnIsolationView`, or not yet recorded); where recorded, the tools the model was sent (`sent`), the tools its definition names that the turn started without (`without_effect`, see [Tools a definition names without effect](agents-and-permissions.md#tools-a-definition-names-without-effect)), permissions and workspace root |
| Elements | Always | Table: element name, source (with optional preview and `full_text`), token count; then the tools' definitions, with each tool's count from `tool_definitions` |
| Changed by plugins | `changes` is non-empty | Each `TurnChange`: who made it (`by`), the part `changed`, its step, round or tool, and the differing parts `before` and `after` |
| Opening | `opening` is recorded | Whether an earlier turn first sent the opening (`first_sent_by`), or why this turn sent it afresh (`opened_for`), and the parts it told the model had changed (`told`): see [What a conversation opens with](agents-and-permissions.md#what-a-conversation-opens-with) |
| Turn graph | The report carries the turn graph | Revision, context programme and succession fillers and fallbacks, added steps (`steps`) with `placed_by`, hooks available or skipped at setup with their placement, and branches |
| Compaction | `compaction_applied` is non-empty | Element name, requested vs actual strategy, tokens before/after, messages removed, how long the pass took, each call's stage, model, usage, duration, stop or failure reason, request and reply |
| Omitted from context | `declared_omissions` is non-empty | Element and reason |
| Fallbacks | `errors` is non-empty | Error message and which fallback assembly was used |
| Warnings | `warnings` is non-empty | Each warning string |

`changes` is read from the audit trail each time (`turn::changes`): completed
`turn_graph_step` events at added steps, `inbound_message_rewritten` (one for
each hook that changed a message: `turn_id`, `location`, and the text `from`
and `to`), `tool_call_rewritten`, `tool_call_refused`,
`provider_call_rewritten` (its `change`) and `provider_call_reply_rewritten`,
found by `metadata.turn_id` (`AuditEventFilter::turn_id`). One wrapper's
rewrites of one streamed reply are one change. `by` is a `plugin`, a
`workflow`, or a `location` where variants can stand in for one another. Lists
are shown without the items both sides begin and end with, and a string is cut
at 16,000 characters. A field only one side has is a change whatever it holds.
A streamed reply passed on byte for byte is none, and one a wrapper is still
holding while the turn runs is left out until more of it is known. A hook's
refusal appears as `tool_refusal` with the call name and reason.

A context a plugin composes reports the messages it wrote itself as an element
named `plugin <name>`.

Where a draw at `slot.<function>` can go more than one way (`SlotDraw::stands_at`),
`served`, that element and every fallback or failure reason in the report give
the location (`the plugin serving slot.context_program`), whichever plugin was
drawn. The `variant_selected` event names the plugin chosen, as does a step
event's `implementation`, beside the `location` the step was drawn at. A
chosen plugin that cannot serve the turn leaves a `variant_not_served` event
for that turn at the same location (`slot::slot_for_draw`), with its reason
and, in `served_by`, what did the work in its place. A hook with a
`function` is recorded as the revision attaches it, and shown by its location.

A `succession-degradation` compaction record's diagnosis details — the walls
answered, each model call (stage, model, usage, report), the synthesis text,
and the turn a reused diagnosis was originally written for — are held in the
turn's recorded context report, returned by `GET /api/turns/{id}/context`,
and the panel's Compaction section shows each recorded model call; the
walls answered and the reused-diagnosis turn are not rendered. The
report retains compaction
decisions from the first assembly and the successor in pass order, even when
their names match.

`AssemblyReport` and `TurnContextResponse` live in
`swage-protocol::client::context`. The stored-context endpoint and
`ContextAssembled` WebSocket event use the same typed report; the frontend
imports the generated `AssemblyReport.ts` projection.

The report's `provider_visible` object also records the resolved effort
for the turn (see [Agents and permissions — Effort](agents-and-permissions.md#effort)):
what was requested, what the adapter sent, and any clamp or substitution.
The inspector panel shows it — requested effort, the level sent, any clamp
and note — and `GET /api/turns/{id}/context` returns it.

## Turn identity in streamed messages

The `turn_complete` WebSocket event carries the turn's `turn_id`
(`swage-protocol::client::websocket`), the same ID a loaded `MessageView`
carries, so `GET /api/turns/{id}/context` can be read for a reply as soon as
it completes.

## Conversation branching

A conversation can be branched from any message. The conversation's detail
carries a `root_thread_id` — the thread it started on — and its `messages`
are that thread's messages. It also carries `most_recent_thread_id`, the
thread something last happened on among the root and the branches not
abandoned (`most_recent_thread` in `thread_selection.rs`): the latest of
a thread's making, a message recorded on it, and a turn of its own starting
or ending (`ThreadStore::latest_activity_by_session`). A branch's copies of
its parent's messages and turns keep their first times, so a branch dates
from its making until something is said on it. A view that was told no
thread opens there. A request that names no thread, a `POST /api/turns`
without `thread_id` among them, still resolves the root
(`resolve_thread_for_session`). A branch is a sibling thread
(`ConversationBranchResponse`) that carries the parent's messages up to the
message it was branched from, then diverges. A branch's messages are read
from `GET /api/threads/{id}` (`ConversationThreadDetail`).

### Routes

| Route | Method | Purpose |
|---|---|---|
| `/api/conversations/{id}/branches` | GET | List a conversation's branches (`ConversationBranchListResponse`) |
| `/api/conversations/{id}/branches` | POST | Branch at a message (`CreateConversationBranchRequest`: `thread_id`, `from_message_id`, optional `before`: `true` ends the copied history immediately before that message) → `ConversationBranchResponse` (201) |
| `/api/threads/{id}` | GET | Read one thread with its messages and, for a branch, its lineage |
| `/api/threads/{id}/abandon` | POST | Abandon a branch: it keeps its history and lineage but takes no further turns. The root thread is refused with 422, and a branch that is `processing`, `abandoned` or `completed` with a conflict |

All four routes are in the client route manifest.

Making or abandoning a branch sends `session_updated` for its conversation,
and a view open on the conversation reads its branches again on that signal,
so a branch an agent makes or closes shows without a reload.

To edit or repeat a request, branch with `before: true` at the request's
message and submit the new text with `POST /api/turns`, `thread_id` set to
the branch's thread. A person-authored
`MessageView` whose recorded `content` was rewritten on admission carries
the text as sent in `submitted_content`; resubmit that, not `content`, so an
inbound hook rewrites it once. Send the request's `MessageView.attachments`
as the submission's `attachments` too: a `SubmitTurnRequest` without
`attachments` is text alone, and nothing is recovered from the request
being repeated. The web client's repeat sends them.

### Branch listing

Each `ConversationBranchResponse` carries `child_thread_id`,
`parent_thread_id`, `branched_from_message_id`, the
`branched_from_preview` (the opening of the branch-point message, absent
when that message no longer exists), the thread's `state` and its
`created_at`. The list is ordered by `created_at`, oldest first; the web
UI's thread switcher numbers branches in that order.

### Thread states

A thread's `state` is one of `idle`, `processing`, `interrupted`,
`completed`, or `abandoned`. Abandoning is terminal: the branch keeps its
history and lineage and refuses further turns.

### Message identity

Every `MessageView` carries its own `id`, its `thread_id` and its
`position`, the recorded message number within its thread. The `id` is what
a branch is taken from (`from_message_id` in the branch request).

### Audit

Both branching and abandoning land in the session's audit trail.

## A message until it is sent

The web client keeps a person's drafts, and messages they sent that the
gateway has not answered for, in that browser alone. The gateway stores none
of it, so no route or tool gives them. Pairing the page again clears them, and
where the browser refuses storage they last until the page is closed. There is
one draft for each conversation, shared by its threads, and one for the
session not yet started. Where a conversation is deleted elsewhere, its unsent
text moves to the draft of a new session.

The page says beside a message how it stands:

| Shown | Meaning |
|---|---|
| **not sent yet** | It waits for the page's connection. Nothing has reached the gateway |
| **held for the next turn** | The gateway has it in the queue, or on a turn that has yet to admit it. A plugin may still refuse it |
| **not sent** | It was written to a connection that was lost, or its turn ended before the gateway stored it, and the conversation's record lacks it |
| **delivery uncertain** | Another tab sent it and does not answer. Read the conversation before sending it again |

A message is given back to the message box, with the reason, when it is
refused or can't be sent.

In a client of your own, give each `send_message` a `client_id` and keep its
text and attachments until one of these settles it:

- `request_recorded` names the `client_id`, or the conversation's record shows
  it on a turn that has ended: the agent has it. A message copied to a branch
  carries the `client_id` without the turn, and settles nothing.
- `message_refused` names it: give the message back to the person.
- The record of a conversation with no turn running has it in none of
  `messages`, `queued` and `arriving`, and it can't still be on its way (see
  `view` below): the agent does not have it, and it can be sent again.

`GET /api/conversations/{id}` gives all three lists. For a message sent on a
branch, read that first for `arriving`, then `GET /api/threads/{id}` for the
branch's `messages` and `queued`. Until the message is settled, go by where
the record has it:

- **In `queued`**, the gateway holds it. Do not send it again, or the agent
  gets it twice. It stays there after a turn that was cancelled or
  interrupted, with no turn running, until another message is sent to the
  conversation or the gateway restarts.
- **In `arriving`**, or in no list while a turn runs, read the record again
  before deciding.
- **In no list, with `view` naming the view that sent it**, the gateway may
  not have read it from that view's socket yet. If the view is your own and
  its connection was lost, connect again and read the record after `attached`.
  If it is another view, read the record again later.

A turn that ends as `cancelled`, `turn_failed`, `turn_interrupted`, `error` or
`shutdown` settles nothing by itself: read the record. After a reconnect,
check each message by its own `client_id`, since an answer can cover others
sent beside it. Keep `retry_of` on a message you send again.

## Image attachments

A message may carry content parts beside its text, submitted as the
`attachments` array on `SubmitTurnRequest` (REST) or the `SendMessage`
WebSocket event. Each attachment is a `MessageAttachment`
(`swage-protocol::client::turn`). The only kind is `{"kind": "image_url",
"url": "…"}`, with an `https` or inline `data:` URL.

### Intake check

`check_attachment_support` (`turn/turn_input.rs`) runs before a turn's input
is admitted, against capabilities derived from the turn's selected model: the
request's model, else the session's, applied through
`effective_session_config`, then `WorkflowCapabilities::for_config`: the claim
`for_protocol` makes for that configuration's provider protocol, narrowed to
no images where the session model's `reads_images` answer is false (see
*Models that read images*). It makes two passes:

1. **Scheme policy.** Every `image_url` must use a scheme listed in the
   `[attachments]` setting `accepted_schemes` (default `["https", "data"]`,
   compared case-insensitively). A URL with no scheme or an unlisted one is
   refused — `image reference scheme `<scheme>` is not accepted` — and the
   refusal is recorded as an `image_reference_refused` audit event with the
   scheme. This pass runs over all references before the provider is
   consulted, so a refused scheme is the refusal given.
2. **Provider capability.** An `image_url` when `vision()` is `false` is
   refused (`the selected model does not read images`, and where the answer's
   source is `check`, that a check found it and where a person overrules it:
   `WorkflowCapabilities::images_refused`); one whose URL form the provider cannot resolve
   (`WorkflowCapabilities::accepts_image_reference`) is refused with a
   message advising a base64 `data:` URL instead.

Each refusal is a `ValidationError` (422). The provider pass is the
per-reference gate: vision support alone does not admit every URL form. `POST
/api/turns` is checked before a turn is recorded. A `send_message` is checked
as its turn is admitted, or for one that was queued, as the queue drains: the
refusal fails the turn, which keeps the message and its attachments. Either
way an unusable reference never reaches the provider.

### Which protocols claim vision

`WorkflowCapabilities::for_protocol` (`swage-gateway/src/capabilities.rs`) sets the
`images` field per protocol. `vision()` returns `true` when `images` is
`Some`. The `images` value also determines which URL forms the intake gate
accepts:

| Protocol | Vision | Image references | Wire shape |
|---|---|---|---|
| `OpenAi` (Chat Completions) | Yes | `AnyUrl` — any `https` or `data:` URL | Typed content-part array: `{"type":"image_url","image_url":{"url":"…"}}` |
| `OpenRouter` | Yes | `AnyUrl` | Same Chat Completions adapter |
| `OpenAiResponses` (Responses) | Yes | `AnyUrl` | `{"type":"input_image","image_url":"…"}` |
| `Anthropic` | Yes | `AnyUrl` | `{"type":"image","source":{"type":"url","url":"…"}}` for URLs; `{"type":"image","source":{"type":"base64","media_type":"…","data":"…"}}` for `data:` URLs |
| `Google` | Yes | `InlineOrHostedFile` — `data:` URLs (carried as `inlineData`) and Google File API URIs (`https://generativelanguage.googleapis.com/…`, carried as `fileData.fileUri`); arbitrary web URLs are refused at intake | `inlineData` blob or `fileData` reference |
| `Codex` | No | — | App Server integration; assembled text only |
| `Antigravity`, `ClaudeSubscription` | Yes | `Inline` — base64 image `data:` URLs | ACP image blocks when advertised, or Claude Code base64 image blocks |
| `Plugin` | No | — | No image mapping |

Vision is claimed only where the adapter's message conversion maps
`ContentPart::ImageUrl` to the wire body (`Protocol::carries_images`). Turn
admission resolves the capability per turn from the selected model's provider
(see *Intake check*). An upload through `POST /api/attachments`
(`attachment.rs`) is classified against the running configuration, read afresh
on each upload so a settings save is followed at once. A session's image
(`image/png` or `image/jpeg`) is judged by the model its next turn would use
(`session_turn_capabilities`), and refused where that model is no longer
offered. Its `text/plain` or `text/markdown` document is taken whatever the
model, and any other type is refused. A topic's upload, which any of its
conversations may use, and the capabilities route read
`AppState::default_workflow_capabilities`: `for_protocol` on the running
default provider's protocol, the adapter's ceiling, never narrowed by one
model's answer.

### Models that read images

`ModelCapabilitiesConfig.reads_images: Option<bool>`
(`models.entries.<id>.capabilities.reads_images`), resolved by
`ModelEndpointConfig::reads_images(protocol)` (`swage-config/src/model.rs`) to
a `ModelAnswer` like the supplied-reasoning answers: the model's own value,
else its listing's (`listed.reads_images`), else what a
[check](#checks-of-a-model) found, else `Protocol::reads_images` (true where
`carries_images`). The protocol is the ceiling: over a protocol that cannot
carry images (`codex`, `plugin`) the
answer is false whatever is set, and `validation.rs` refuses `reads_images =
true` there. Consumers:

- `WorkflowCapabilities::for_config` — image attachments refused at intake.
- `SessionModel.reads_images` — `swage.model()`.
- `ProviderCapabilitiesResponse.carries_images` / `.reads_images` — the
  Settings model row shows a **Reads images** choice only where the
  protocol carries images.
- `model_provider` — `list`/`update` report `reads_images` and
  `reads_images_source` (a `CapabilitySource`); `update` sets or clears it (action
  `set_model_reads_images`) and refuses `true` for a provider that cannot
  carry images.
- `ProviderConfig::reads_images` (`with_images_read`, set from
  `EntryServing` in `startup.rs`) — `messages_for_model` strips tool-result
  image data before the adapter builds its body, so a model that reads none
  is sent text in their place.
- `turn_recent_result_images` (`turn/configuration.rs`) — zero for a model
  that reads none (see *Images in tool results*).

### Model listing capabilities

A provider's model listing can declare, for each model, any of the fields below.
A plugin adapter's `models()` returns the same fields beside each `id`
(`DiscoveredModel`).

| Field | Says |
|---|---|
| `name` | Display name |
| `context_window`, `output_limit` | Token limits |
| `reads_images`, `supports_tools`, `several_tool_calls` | Whether it takes images and tools, and makes several tool calls in one reply |
| `effort`, `default_effort` | Its effort control and default level |
| `effort_parameters` | The request fields the effort goes in: `level`, `switch` and `off_level` |
| `reasoning_replay` | How far earlier reasoning is sent back |
| `reasons` | Whether it reasons at all; `false` means it accepts no supplied reasoning |
| `answers_chat` | `false` for an embedding, speech-recognition or other non-chat model |
| `effort_change_costs_cache` | Whether a change of effort loses the prompt cache |

**Precedence.** Each value a model is served with is the row's own setting,
else the listing's, else what a [check](#checks-of-a-model) found, else the
protocol's default. `model_provider` and Settings report which ([Checks of a
model](#checks-of-a-model) lists the sources). One exception: effort levels
Swage documents for the model's ID win over a listing's on/off switch for
which neither the row nor the listing names a request field. A listing's
default effort applies only where the model's effort control serves that
level.

**Formats read.** For each entry the first format that gives a value wins; a
field in the wrong shape is left unset and the rest still count.

1. The entry's `swage` object, holding the fields above. Only this format can
   give `effort_parameters`, `reasoning_replay` or
   `effort_change_costs_cache`.
2. OpenRouter's `architecture`, `top_provider`, `supported_parameters` and
   `reasoning`.
3. A listing that says a model reasons and names no levels: Chutes's
   `supported_features`, OpenRouter's `supported_parameters` naming
   `reasoning`, Phala's `reasoning.default_enabled`. It gives an on/off
   switch, or no control where `reasoning.mandatory` is true.
4. Plain `name`, `context_length`, `context_window` or `max_model_len`, and
   `type`.

llama-swap's `meta.llamaswap` is not read. A plugin's provider wrapper can add
a `swage` object to each entry as the listing passes through it. Google's
listing (`GET /v1beta/models`) offers the models that serve `generateContent`.
Anthropic's gives each model's display name, whether it reads images, its
effort levels and whether thinking can be switched off (control `off_only`
where it can and no level is given).

**Which file holds what.**

| File | Holds | Written by |
|---|---|---|
| `config.toml` | A `[models.entries.<key>]` row for each model the owner decided something about, and the owner's `[models] default`. `offered = false` switches a model off | Settings, `model_provider`, `settings`, or by hand |
| `model-listings.json`, beside the install's `config.toml` | What each provider last listed, a default Swage chose, and what [checks of a model](#checks-of-a-model) found (`checks`) | The gateway alone; do not edit it. A file that cannot be read counts as empty, with a warning at start |

An unknown key in a row, its `capabilities` or its `effort_parameters` is a
configuration problem.

**Which models are offered.** The rows, matched to the listing by provider and
model ID, and every listed model no row names, under the key
`<provider>/<model>`. Left out: a model switched off, and one with no row that
its listing has dropped or says does not answer chat, unless it is the
default. A model with a row that its listing dropped stays, with
`missing_from_listing`. A listing counts only for the endpoint, adapter and
credential it was read from.

**The default model.** The owner's, else one Swage chose
(`default_model_automatic` in the settings document): its earlier choice while
that is offered, else the same provider's same upstream model under another
key, else the first offered key in sort order. A save that names another
`default_model` makes it the owner's; a settings change that names one with
`default_model_automatic` true makes it Swage's choice.

**When a listing is read.** At start and hourly for every provider but those
that run an installed program (Codex, Antigravity, Claude subscription), when
a saved provider's section is opened in Settings (a closed one is not asked),
on **Refresh models**, and by `settings`' `discover_provider_models` (`POST
/api/settings/providers/{id}/models/refresh`; 422 `provider_key_unavailable`
where the configured key could not be read locally, 502
`provider_unreachable` where its server could not be connected to, 502
`provider_error` where the provider cannot be read otherwise, a 403 to a key
included, 500 `internal_error` where Codex could not be
started or asked and 503 `provider_runtime_unavailable` where Antigravity or
Claude Code could not, and 502 `provider_refused_key` where its endpoint
answered 401, answered 403 to a request with no key or with a code that names
the key, answered 400 with a code, type, status or reason that
names a refused key (`invalid_api_key`, `authentication_error`,
`UNAUTHENTICATED`, Google's `API_KEY_INVALID` and `API_KEY_EXPIRED` among
them) or an `INVALID_ARGUMENT` whose message names the API key, or its adapter
reported an authentication failure; an `openrouter` provider with a key is
also asked at `<base>/key`, since its listing answers any key, and a 401
there, or a 403 that names the key, is the same refusal). No read changes an owner setting or
`config.toml`. One that changes the saved listing is recorded as a
`configuration_change` with action `follow_model_listing`. Its source is
`settings`, with the calling session, for `discover_provider_models`, and
`model_listing`, with no session, for every other read. A failed read changes
nothing: one asked for returns the error, and one at start or on the hour is
logged. A read made with unsaved changes to the provider's endpoint, or with a
key typed and not saved, returns the models and saves nothing.

**What a save refuses.**

- A Light work model that is not offered, the one in force included.
- A newly named default or diagnosis model that is not offered.
- Removing the owner's default in force from `models`, unless the same save
  names another `default_model` or leaves the choice to Swage (`default_model`
  `""`, or `default_model_automatic` true). Switching that default off is not
  refused, nor is removing one Swage chose while `default_model_automatic`
  stays true: Swage chooses again from what is offered.
- Switching off, removing or making ambiguous a model that a diagnosis setting
  names. A diagnosis model that was already unavailable refuses no save that
  leaves it alone.
- A default, Light work model or diagnosis model name that two providers could
  have written, such as `local/sub/alpha` with providers `local` and
  `local/sub`, until a row says which it is.
- A new or changed `default_effort` that no request would carry: any on a
  model served no effort control, and any but `off` on one that can only be
  switched off.
- A key, address, protocol or adapter for a provider whose key or address was
  changed elsewhere since the `model_baseline` the request carries: 409, "The
  address or key for provider '<id>' changed elsewhere. Check both before
  saving."
- A change to the models, the generation presets, the set of providers, or a
  provider's protocol or `api`, that breaks a topic's or an agent's
  `config.toml`. The refusal names each file and setting.

**Effort fields.** `effort_parameters` is honoured where the model is spoken
to over Chat Completions, on `openai` and `openrouter`, and refused on an
`openai` provider with `api = "responses"`. Its `level` and `switch` are each
`{key, placement}`, with `placement` `body` or `chat_template_kwargs`. Without
them the level goes in `reasoning_effort`, and `off` is sent as `off_level`,
else as `none`. An on/off switch needs a `switch` field on `openai`; on
`openrouter` it goes in `reasoning.enabled` where none is named. A model
switched on counts as no named level for `minEffort`.

**Output limit.** The caller's or preset's, else the row's own, else the
listing's, else the adapter's. An endpoint that states a lower limit than the
adapter's documented one is held to it until the gateway rebuilds its provider
connections; `model_provider` reports that as `provider`.

**Tools.** A model with `supports_tools` false is sent no tools, and the turn's
record says so under `tools_withheld`.

### Storage

Stored messages carry attachments as opaque JSON in the `attachments`
column of the `messages` table (`TEXT NOT NULL DEFAULT '[]'`). The
`MessageView` returned by the API includes the `attachments` array.
Provider formats vary. OpenAI Responses uses a `content` array with
`input_text` or `output_text` parts even for text-only messages. Google
uses a `parts` array containing text objects. Image messages use the
provider-specific parts described above.

## Reference material

Reference material is text registered against a session or a topic for its
agents to read.

| Request | Does |
|---|---|
| `POST /api/materials` | Registers material and answers `201` with a `MaterialResponse`, whose `id` the other requests take |
| `GET /api/sessions/{id}/materials`, `GET /api/topics/{id}/materials` | Lists a session's or a topic's material, `{"materials": […]}`, each with its `status` |
| `GET /api/sessions/{id}/materials/attached` | Lists what is attached to a session now, `{"materials": [{"id", "title"}]}` (`AttachedMaterialsResponse`): no text, and nothing archived or moved elsewhere |
| `GET /api/materials/{id}` | Reads one, with its `content_text` |
| `POST /api/materials/{id}/archive`, `POST /api/materials/{id}/restore` | Takes one out of context, or puts it back |
| `POST /api/materials/{id}/promote` | Moves one to another session or topic and answers with its `MaterialResponse`. `PromoteMaterialRequest`: `scope_kind` (`session` or `topic`), the matching `session_id` or `topic_id`, and `relative_path`, its path there |

`CreateMaterialRequest`:

| Field | Value |
|---|---|
| `scope_kind` | `session` or `topic` |
| `session_id`, `topic_id` | The one `scope_kind` names is required, and the other is refused |
| `title` | Required, not blank |
| `relative_path` | Required, not blank: where the text is kept under the scope's own materials directory |
| `mime_type` | Optional, default `text/markdown` |
| `content_text` | Required, not empty |

From a conversation, the `conversation` tool's `create_material`,
`list_session_materials` and `archive_material` make the same requests.

Each turn's context lists the active material of its session and of its
topic: title, type, size and id. A material with a `text/` MIME type is
quoted whole when it fits 4 KiB and what is left of the turn's 16 KiB quote
budget. Read any other with `reference_read` using the id as `reference`, optional `offset_bytes`
(the last result's `next_offset_bytes`) and optional `max_output_bytes`,
bounded by `[tools] max_output_bytes`. Archived material, and material of
another session or topic, is left out of the context and refused by
`reference_read`. The requests above, and the `conversation` tool's
`list_session_materials`, still return archived material with its text;
only the `attached` listing leaves both out.

A change to a session's material, whoever makes it, sends
`session_materials_changed` with the `session_id` on the work-surface
channel. The composer reads the `attached` listing again on it, so its
list costs nothing at a turn's start and end, which send `session_updated`
alone, and no session list is read again for a file attached.

The composer's **Attach files** and **Attach folder** register text files as
session material. A folder of more than 500 files, dot-paths aside, is
rejected whole; empty files, files over 1 MiB and files holding a NUL
character are skipped. That leaves out most images, but an SVG is text and is
registered. A PNG or JPEG chosen with **Attach files** goes with the next
message as an [image attachment](#image-attachments) instead.

## Provider setup

The gateway starts without a provider/model pair; messaging remains
unavailable until one is configured. In **Settings → Providers**, use **Add
provider**, and choose a kind. For **OpenAI compatible**, enter **Provider
name** and **Base URL**, then choose **Add this provider**. Paste the
credential into **API key**. This tab autosaves; wait for the saved notice and
stored-credential indicator before continuing. A provider's section
(`section[data-provider-id]`, header `button.provider-collapse`) starts closed
on every visit; one added on that visit, one a link names
(`/settings/providers?provider=<id>`), one whose Base URL is unfinished or
refused and one whose key waits for a check of its address (**Check address
and key**) start open. **Base URL** is above **API key** on every provider
that takes a key; a `plugin` provider has **Adapter** before both. A new key
becomes an encrypted managed `provider_key` secret named `<provider display
name> API key`, with `metadata.provider_id` and a `metadata.description` line,
and the saved provider entry receives its `api_key_secret_ref`. No shell
export is needed. The key field replaces that secret on a later paste; over a
key read from the environment or a file, one whose `metadata.provider_id` is
another provider's, or one another provider also names, the page sends the
pasted key with no `api_key_secret_ref`, which stores a new secret for this
provider and leaves the other where it is. For any client, a save that sends
`api_key` with an `api_key_secret_ref`:

- is refused with 422 where the reference is an `env` or `file` secret, so
  leave the reference out;
- rotates a managed secret only where its `metadata.provider_id` is this
  provider, the provider's endpoint is unchanged and nothing else names the
  secret: no other provider in the request, in the running configuration or in
  `config.toml` on disk, and no topic's or agent's `config.toml` (one that
  cannot be read counts as naming it);
- otherwise stores a new secret and leaves the named one as it is.

**Use another saved key** sets `api_key_secret_ref`; **Use no key** clears it.
A listing refused with `provider_refused_key` is said at the key field (**Key
refused**) while the provider has a key, and beside the models as a key not
yet entered while it has none. A local failure to read the configured key
(`provider_key_unavailable`) appears at the key field as **Key unavailable**.
Read `provider_problems` in Settings by provider ID. The heading shows
`key_unavailable` (**Key unavailable**) before `not_reached` (**Cannot
connect**), then `key_refused` (**Key refused**, or **Key needed** without
a key). The first two belong to the configuration. Replies belong to the
`ProviderAccount` (server and key mark) actually used, across provider IDs.
Changing the file or losing it temporarily does not erase that account’s
history. This state lasts until gateway restart (`provider_standing.rs`).

- A successful listing clears a listing refusal. Only an answered
  completion clears a message refusal for that account.
- A completion answered despite a listing refusal makes further listing
  refusals inconclusive until the next successful listing.
- A forbidden listing alone is inconclusive. Before a completion succeeds,
  an unexplained 403 to a message counts as a key refusal. Forbidding
  both listing and message also shows a refusal.

Within one turn, `LiveWork` blocks later requests to a refused account,
including summaries, delegated turns, [workflow workers](workflow-engine.md#agent-model-fallback)
and end hooks. In-progress checks on that account stop asking further
questions. Requests already sent may finish. A new independent turn can
try again. Keep this separate from the provider’s displayed status.

A Codex, Antigravity or Claude subscription provider takes no key and no
address: the installed program holds the sign-in.

| Settings kind | `protocol` | Endpoint contract |
|---|---|---|
| OpenAI | `openai` | Chat Completions or Responses, found by asking each model ([Checks of a model](#checks-of-a-model)); appends `/chat/completions` or `/responses` to the base URL |
| OpenAI compatible | `openai` | The same, on the supplied base URL |
| None; a release stored it | `openai-responses` | Responses for every model, never asked; shown as **OpenAI** or **OpenAI compatible** with **OpenAI API** set to **Responses** |
| Anthropic | `anthropic` | Anthropic Messages |
| Google | `google` | Google generative language API |
| OpenRouter | `openrouter` | OpenRouter's Chat Completions endpoint |
| Codex | `codex` | None: the gateway runs the installed Codex program on a ChatGPT sign-in. See [Codex](#codex) |
| Antigravity | `antigravity` | None: the gateway runs the installed `agy` on its Google sign-in. See [Antigravity and Claude subscription](#antigravity-and-claude-subscription) |
| Claude subscription | `claude-subscription` | The installed `claude` uses a subscription by default. Set `program_setup = true` to allow [Claude Code's own setup](#antigravity-and-claude-subscription) |
| Plugin adapter | `plugin` | The endpoint an installed plugin translates for; offered once a plugin declares an adapter. See [Plugin model provider adapters](#plugin-model-provider-adapters) |

The Responses adapter sends each tool with `"strict": false`. The API takes
a function whose `strict` is omitted as strict, which makes the model fill in
every property, so an optional argument would arrive with an invented value
and two that exclude one another would arrive together. The tool's own
`required` list and its local validation decide what a call must carry.

An OpenAI-family proxy's **Base URL** must include its API prefix (for example
`https://api.example.com/v1`). `providers.entries.<id>.api`
(`chat_completions` or `responses`; **OpenAI API** under **More connection
options**) sets the API for every model on an `openai` provider and is refused
on any other protocol. Anthropic and Google base URLs precede the protocol
paths the adapter adds (`/v1/messages` and `/v1beta/models/...`,
respectively). The **OpenAI** kind defaults to `https://api.openai.com/v1`.

After the provider is saved, every model its listing names is offered without
being added (key `<provider>/<model>`), less any the listing says cannot
answer chat; **Refresh models** reads it again now, and a model the listing
does not name can be entered by its upstream ID beside **Add model**. Each row
opens with a switch (`role="switch"`, no visible label, accessible name `Offer
<key>`) that withholds the model everywhere a model is chosen while keeping
what is set on it. The Light work model and the diagnosis models are kept on
with their switches disabled, and named in a **Kept on:** line above the rows.
**Switch on** and **Switch off** above the rows do the same to all the
provider's other models, or to the ones a typed search found. **Offer only
this** on a row (**Keep this and required models** where some are kept on)
switches off every other model of the provider but those kept on. **Make
default** on a row (or the **Default model** selector) chooses the default; on
the row of a default Swage chose, **Keep as default** makes it the person's
choice; a chosen default's row has neither. A row's settings open with
**Name** (`input[aria-label="Name for <key>"]`), the first of the model's
`aliases` and what the composer, the default and Light work choices, an
agent's definition and a topic's settings show in place of the key
(`frontend/src/lib/model-names.ts`; `ModelEndpointConfig::shown_name` for the
names served with a conversation's model choices); other aliases are listed
under it, and with the field emptied the first of them is the name. A save
that gives a model a name another model has as key or alias is refused with
422, naming the other model. Wait for autosave confirmation. Discovery reads
the saved credential; an endpoint that lists without one does not prove a
credential works. Successful Settings saves apply provider/model changes to
new turns without a gateway restart. Restart the gateway after hand-editing
`config.toml`.

`models.default` selects a catalogue entry; that entry's `provider_id` selects
the provider and `model_id` names the upstream model. An interactive turn uses
the selected entry's provider and that provider's saved URL, protocol and
credential, including when another entry shares the upstream model ID. `[providers] default` does not select the
provider for a model's turn. A failed selected route surfaces an error naming
the provider and endpoint instead of silently using another configured route.

`models.light`, the **Light work model** in Settings → Providers, is the key
of the model that work marked light runs on where nothing names a model for
it: a `delegate` call or an agent definition with `light_work` set, a wake
gate, and a workflow's model role with `lightWork` set. A topic's or an agent's configuration file overrides it. Empty, or
in a catalogue that does not offer the key, the mark changes nothing. A key
that is switched off or names no model is a configuration problem on
`models.light`.

A conversation's model is the catalogue key in `selected_model_id`
(`ConversationSummary`, `ConversationDetail`). A delegated child without one
runs on the model it was started with, which
`ConversationDetail.inherited_model` gives as `{key, name, effort_choices,
unavailable_reason?}`. One created without a key takes its scope's default
when its first turn starts, by a write that leaves a key chosen meanwhile in
place. The composer's choices for a scope are `model_catalogue`
(`ConversationModelCatalogue`: `offered`, key to display name; `switched_off`;
`default_model`; `configuration_error`) on each entry of `GET
/api/agent-definitions` and `GET /api/topics/{topic_id}/agent-definitions`.
Every turn checks the key against the session's scope
(`conversation_model_config`, `turn/configuration.rs`) and is refused, never
moved to the default:

- a key the scope no longer offers: "This conversation's model '<key>' is
  switched off in Settings." or "… is no longer offered.", opening "The model
  configured for agent '<agent id>' '<key>' is …" where the conversation has
  no key of its own;
- a scope whose topic or agent configuration switches off every model it
  has: "No model is offered for this conversation: every model it could
  run on is switched off in Settings. Switch one on and send the message
  again.";
- `unmatched_model_choice` set: a model choice stored by release 0.0.2 or
  0.0.3 that the upgrade could not match to one model, kept as given: "The
  conversation's previous model choice '<choice>' could not be matched during
  upgrade." Choosing a model for the conversation clears it.

The first and the last end with what to do: "Choose another model for the
conversation and send the message again." for a turn; "Send a message with
another model chosen for the conversation, then attach the image again." for
an attachment, and "… then use the control again." for a reply control.

`PUT /api/conversations/{id}/model` with `{model}`, a catalogue key or alias,
chooses the conversation's model without sending a message, from its next
turn.

`SubmitTurnRequest.model` (`POST /api/turns`, the follow stream's `submit`)
runs that one request on another model and leaves `selected_model_id` as
it is; a conversation with no key does not take the
default from it. The name is resolved to its catalogue key once, at
submission (`resolve_requested_turn_model`), and a queued request runs on
that key. The checks above do not apply to it; the submission is refused
instead with 422 where the name is a key switched off in Settings
("unknown model '<name>': it is switched off in Settings. Choose an
offered model."), an alias several entries share ("ambiguous model alias
'<name>'; choose a catalogue key"), or names nothing ("unknown model
'<name>'; available models: …"), and where the scope offers no model.

`swage run --model <key>` creates its new conversation with
`selected_model_id` set to that key and also sends it as
`SubmitTurnRequest.model` (`cli/run.rs`), so the conversation keeps the model
for later turns. A `send_message` frame's `selected_model_id` is not a
one-request override either: it makes the named model the conversation's
model, as its key, and fits the conversation's effort to it
(`conversation_model.rs`), and a message that waits in the queue runs on that
key.

For file configuration, register a governed secret first (below), then use
the returned `reference` verbatim. The IDs below are placeholders:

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

Configure the provider and model before starting the first turn or handling
sandbox/tool approvals. The [first-session procedure](first-session.md)
starts after setup.

### Earlier reasoning

`models.entries.<id>.capabilities.reasoning_replay` (`ReasoningReplay` in
`swage-protocol/src/client/settings.rs`) sets how far a model's earlier
reasoning is sent back to it. Settings → Providers shows **Earlier
reasoning** on rows for providers that support replay.

| Value | Settings choice | Sent back |
|---|---|---|
| absent | From listing (…) where the listing declares one, else Provider default | The listing's `reasoning_replay` where it declares one; otherwise `every_request` for protocols `openai`, `openai-responses`, `anthropic`, `google`, `openrouter`; `off` for `codex`, `antigravity`, `claude-subscription` and `plugin` (`Protocol::default_reasoning_replay`) |
| `every_request` | Sent back | On requests after a tool result and on every later turn |
| `tool_rounds` | Within a turn only | Only within the producing turn, on requests after its tool results |
| `off` | Not sent back | Never |

- Resolution per turn (`turn_reasoning_replay` in
  `turn/configuration.rs`): `off` for providers that run an installed
  program, plugin and missing providers.
  For the other providers, use the model's own value, then its listing's
  (`listed.reasoning_replay`), then the session's draw at
  `turn.reasoning_replay_default`, then the protocol default.
  `ModelEndpointConfig::declared_reasoning_replay` (own, then listing)
  is also what the provider adapter is built with.
- Reasoning is kept as `NativeReasoning` (`format`, `provider`, `model`,
  `item`) and goes back only where all three match the turn's model entry's
  provider id, upstream `model_id` and protocol form. Another model's
  reasoning is dropped from history (`keep_reasoning_sent_back` in
  `turn/history.rs`). A branch copies the reasoning of each turn it copies
  (`provider_round_reasoning` rows, those recorded by the branch's cut),
  so the branch has it; whether its next request sends it is decided by
  `keep_reasoning_sent_back` as above.
- Reasoning kept for sending back counts in the compaction estimate and the
  context tokeniser, at a quarter of its stored length in tokens.
- `openai-responses`: a value of `tool_rounds` or `every_request` adds
  `include: ["reasoning.encrypted_content"]` to every request; `off` never
  adds it; absent adds it only for a model the adapter recognises as
  reasoning or a request that sets effort.
- The setting does not change effort; see
  [Effort](agents-and-permissions.md#effort).
- A Settings save or a `model_provider` `update` applies from each
  session's next turn; a hand edit of `config.toml` needs a restart.
- `model_provider` gives a model on a `codex`, `antigravity`,
  `claude-subscription` or `plugin` provider as `off`
  from `protocol_default` and refuses a `reasoning_replay` argument for it,
  `null` included; on the other protocols `null` clears the model's own
  value (see
  [Configuration in conversation](agents-and-permissions.md#configuration-in-conversation)).

### Reasoning inline in the reply

The Chat Completions adapter (`openai` and `openrouter` protocols;
`swage-provider/src/inline_thinking.rs`, used from `openai.rs`) reads an
opening `<think>…</think>` block out of the reply text as reasoning
(`StreamChunk::Reasoning`), fresh for each response:

- The text must open, after optional whitespace, with exactly `<think>`
  (case-sensitive); the first `</think>` closes the block. Tags split
  across stream fragments are matched. Text after the block is the reply,
  with the line breaks after the block removed; a later `<think>` stays
  literal. A block never closed is reasoning to the end of the stream.
- Reasoning the server supplies in a field of its own (non-empty
  `reasoning` or `reasoning_content`, or `reasoning_details` other than
  null, `[]` or `{}`) turns the reading off: for a whole response, at
  once; in a stream, only until some inline reasoning has gone out, after
  which the reading stands and the field's reasoning is recorded too.
- The text read out ahead of the reply (whitespace, block and the line
  breaks after it) is kept with the reply's native reasoning as
  `reply_opening`. Where `keep_reasoning_sent_back` keeps that reasoning,
  `OpenAiProvider` prepends it to the assistant message's content
  (`OpenAiContent::opened_by`), so the request carries the block as the
  server sent it; where it is dropped, the content goes without it.

### Supplied reasoning

Two per-model answers, each `Option<bool>` in `ModelCapabilitiesConfig`
(`swage-protocol/src/client/settings.rs`), resolved by
`ModelEndpointConfig::accepts_supplied_reasoning` and
`::drops_earlier_reasoning` (`swage-config/src/model.rs`) to a
`SettledAnswer { answer, source }` (`source`: a `CapabilitySource`;
`why()` words it, and it converts to the
`ModelAnswer { answer, source, why }` that `swage.model()` gives): the
model's own value, else, for `accepts_supplied_reasoning` alone, `false`
from the `Listing` where the listing says the model does not reason
(`listed.reasons == Some(false)`; a listing saying it does reason leaves
the rest to answer), else what a check found
([Checks of a model](#checks-of-a-model)), else
`Protocol::accepts_supplied_reasoning` / `::drops_earlier_reasoning` of the
protocol the model is served over. No listing answers
`drops_earlier_reasoning`. The
`model_provider` tool reads its `_source` fields from the same resolution.

| Protocol | `accepts_supplied_reasoning` default | Wire form when accepted | `drops_earlier_reasoning` default |
|---|---|---|---|
| `openai` | true | `reasoning_content` on the assistant message, unless the message's own reasoning is sent | true |
| `anthropic` | false | unsigned `{"type":"thinking","thinking"}` block after any sent-back thinking | false |
| `openai-responses` | false | `{"type":"reasoning","summary":[],"content":[{"type":"reasoning_text","text"}]}` item before the message | true |
| `google` | false | `{"text","thought":true}` part opening the content | true |
| `openrouter` | false | as `openai` | true |
| `codex`, `antigravity`, `claude-subscription`, `plugin` | false | plugin adapter: the field stays on the handed message only when accepted | true |

- Settings: `POST /api/settings/provider-capabilities`
  (`describe_provider_capabilities`, `settings.rs`) answers each protocol's
  two defaults as `ProtocolDefault { answer, grounds }`, which the model row
  (`ProviderModelManagement.svelte`) shows for a row not yet saved; a saved
  row shows its `found` answers with their sources. The row sets or clears the model's own value in
  `capabilities`, which a save carries whole.
- `ProviderConfig::with_supplied_reasoning` (set in `startup.rs` provider
  construction) carries the resolved answer;
  `ProviderConfig::messages_for_model` leaves out
  `ProviderMessage.supplied_reasoning` and images the model does not take
  before each adapter builds its body, so the request snapshot the inspector
  shows matches what was sent.
- `RecordingProvider` (`completion_record.rs`), which wraps each model's
  adapter beneath its retry, is given the catalogue name and `why`
  of a model that refuses supplied reasoning
  (`refusing_supplied_reasoning`, set in `startup.rs`). Every request to it
  whose messages carry `supplied_reasoning` writes a
  `supplied_reasoning_left_out` event (entity: the `completion` event's id;
  metadata `turn_id`, `completion_id`, `model`, `messages` positions,
  `why`) beside that completion, whichever site supplied it: a
  `model_call` step, a `context_program` step or body.
- A turn's assembly tokeniser (`turn::assembly_tokeniser`) counts
  `ChatMessage::supplied_reasoning_token_estimate` only where the session
  model accepts supplied reasoning
  (`TiktokenTokeniser::for_supplied_reasoning`), so reasoning the request
  will leave out drops no history. The same answer
  (`turn::accepts_supplied_reasoning`) reaches the agent runtime as
  `AgentConfig::accepts_supplied_reasoning`, and its compaction and the
  succession threshold check measure the messages as sent
  (`compaction::SuppliedReasoning`): the byte bound, the provider's count and
  the estimate alike.
- `ResolvedConfig::session_model()` gives the `SessionModel` that
  `swage.model()` answers.

### Short replies

`ModelCapabilitiesConfig::short_replies` (`Option<bool>`) says whether
requests ask the model for short replies, resolved by
`ModelEndpointConfig::asks_for_short_replies(&ProviderEndpointConfig)` to a
`SettledAnswer`: the model's own value, else true only for a
model served over Responses on a provider whose `request_base_url()` host is
`api.openai.com` and a model id `gpt-<n>…` with `n` ≥ 5 and no `-chat`
part. A session's draw at `turn.short_replies_default` answers for a model that
sets none (see agents-and-permissions.md).
`ProviderConfig::with_short_replies` (set in `startup.rs` from
`EntryServing`) carries it, and the Responses adapter sends
`text: {"verbosity": "low"}` where it is true; no other adapter sends a
reply-length preference. Config validation refuses `short_replies = true`
(`false` and unset are accepted) on a row whose provider is not
`openai-responses` or `openai` with `api` unset or `responses`, at
`models.entries.<id>.capabilities.short_replies`.

### Checks of a model

Swage finds what neither a person nor a listing says by asking the model.

- **Where answers live.** `ModelListings.checks` in `model-listings.json`, by
  provider and model for the endpoint asked (`ListingEndpoint`) and the mark of
  the key sent (`KeyMark`). API discovery (`api`) belongs to that account and
  model. `findings` holds the other answers by the API asked over
  (`chat_completions`, `responses` or `native`), each with `found` for the
  endpoint itself and `upstreams` by the name a relay's replies give
  (`provider` in OpenRouter's). `ModelListings::found_of` uses the serving API
  and requires agreement across named upstreams. Each answer is a
  `Checked { answer, failed, checked_at }`; no `answer` is "not known". A
  failure at one upstream leaves a disagreement or missing answer unsettled.
  `ProviderKeys::retain_current_findings` drops the answers of a key once
  another is read in its place. A key that cannot be read keeps them.
- **Sources** (`CapabilitySource`): `model`, `provider` (the provider's `api`,
  or `openai-responses`), `listing`, `check`, `protocol_default`, `not_known`.
- **API.** `ProviderEndpointConfig::settled_api` gives the model's
  `served_api` and `ModelEndpointConfig::served_over(&Protocol)` the protocol
  its requests are made in.
- **When.** Before a model is used, in a turn, a delegated child or another
  completion, the API is asked for where unknown and waited for, and the rest
  is queued until no turn has run for five seconds (ten minutes at most). A
  save that newly offers up to three models as rows of the person's queues
  them, and one that newly offers more queues none of them; a model newly made
  Default or Light work is queued either way.
- **Asked again.** A failed API question after 60 seconds, at a use; another
  failed question after 30 minutes, at a use; an answer of "could not tell"
  only by `POST /api/settings/providers/{id}/models/check` (`{ model_id }`;
  **Check again**; the `settings` tool's `check_provider_model`), which asks
  everything the listing leaves open. It is refused for a provider that runs
  an installed program or a plugin's adapter.
- **API question.** A greeting capped at 16 tokens, again without the cap where
  that is refused with 400 or 422. Any other 4xx, a 5xx or a body that holds no
  reply tries the other API; 401, 402, 403, 408, 409, 425, 429, a timeout or no
  connection stops, since neither API would answer.
- **Reasoning questions.** A code word is put in reasoning alone, then asked for.
  Naming it is a yes. Otherwise the prompt's token count with and without the
  reasoning decides: 10 or more apart it reached the model, 3 or fewer it did
  not, anything between or no counts is "could not tell". So is a small
  difference for earlier reasoning where the reply that gave it came to fewer
  than 20 tokens, or the provider did not say: too little to show either way.
- **Images and tools.** A two-colour picture whose colours must be named; two
  tool calls asked for at once with `parallel_tool_calls` true where the API
  takes it. A refusal counts as a no only where the same request without the
  picture or the tool is answered. A refusal of the picture must also say that
  the model or endpoint takes none (`image_refusal.rs`); any other is "could
  not tell". A turn's own Responses requests carry `parallel_tool_calls: false`;
  its Chat Completions requests do not carry the field.
- **Key.** A check takes the key in force when it starts, after queuing.
  It keeps findings only for a connection still in force. A key failure
  stops further questions. `ProviderError::never_sent()` excludes invalid
  configuration, unavailable key or client, a prior refusal, failure to
  connect and a stop with `sent: false` from request and failure counts.
  Leave these questions open. A timeout alone still counts as an attempt.
- **Reply.** `ModelCheckResponse` gives `requests`, how many were sent, and
  `failures`, why each that failed did, masked of stored secrets.
- **Record.** Each request is a `completion` event and a model call with purpose
  `model_check`, made outside a session and naming the session that set it off.
  The wording of a check's requests is chosen and recorded for each check at the
  experiment location `prompts.model_check`.
  Keeping findings is a configuration change by `model_check`.

## Providers that run an installed program

`codex`, `antigravity` and `claude-subscription` providers take no address and no
key: a program installed on the gateway's machine (`codex`, `agy`, `claude`; the
provider's `command` overrides the name) holds the sign-in and runs the
turn's model loop. They serve conversation turns only. Work that asks for one
completion, and a delegated agent, is refused on them.

One path runs all three (`swage-gateway/src/installed_program/mod.rs`,
`run_turn`). `HostedTurn` (`swage-agent/src/agent/hosted_turn.rs`) owns the
Swage side of the turn, so its tool calls, questions, stop and stored reply
take the paths of a native turn. A program's driver is a `Worker`
(`program.rs`): it works on one prompt and says what it hears as `Heard`;
everything else is shared:

- **Steps.** `model_call` before-steps run once a turn, over the whole
  context, before the program is started. What the turn is to answer is told
  apart from what was said before it (`request.rs`): a step that takes out all
  there was to answer fails the turn, and no message that an earlier turn
  answered takes its place. Where a step changed what was said before the
  prompt, or took out a note that corrects what the program goes by, the
  program's kept conversation is neither resumed nor kept. An
  after-step's text is held until the steps return; a required step that failed
  leaves a reply neither shown nor stored.
- **Prompt.** A program that starts afresh is asked every message the turn
  answers, those that waited for it together included, and is given the rest
  as what was said before.
- **Conversation.** `threads.program_conversation_json` keeps the program's
  conversation id, the setup it was held under (provider, command, folders and
  what the driver's `opens_with` adds), the last turn it served, and what was
  said and which tools were called in the thread before it began, which goes
  with the instructions of every turn that resumes it. A turn resumes it only
  when that is the thread's previous turn, the setup is unchanged, the
  conversation has not [opened
  afresh](agents-and-permissions.md#what-a-conversation-opens-with) in a way
  that leaves the program behind, every note of what has changed since reached
  the context, and the driver can still go on with it
  (`kept_conversation`, `Worker::still_has`); a program that finds its
  conversations by folder (`keeps_by_folder`) never does where the session's
  tools run on a paired remote device. A resume that fails before anything
  comes of it starts over once with the whole conversation. A call or an
  action the turn took up counts as something that came of it. The model is no
  part of the setup: each prompt names its own.
- **Calls.** `HostedTurn::call_tool` runs a call of the session's tools as a
  native call, its record opened first and refused where that fails.
  `tools.max_identical_failures` ends the turn as on a native one.
- **Leave.** `requests.rs` settles what an action of the program's own needs
  with `ProgramAction` (`turn/access/program.rs`) and reviews it with
  `HostedTurn::review`, all but one on files the program keeps for itself
  (Antigravity's notes on the conversation, the descriptions of the session's
  tools), which is let go ahead. Requests for leave wait for earlier calls,
  and the turn asks one question at a time. Each answer is recorded first as
  an `installed_program_action` audit event (`request`, `reviewed_as` with
  each tool and its arguments, `allowed`, `reason`); if the record cannot be
  written, the action is declined.
- **What nobody waits for.** An action or a call the program no longer waits
  on is stopped and settled as cancelled, and its question withdrawn, so
  neither holds the turn open.
- **Own actions.** What a program did itself is a tool call of the turn
  (`HostedTurn::began_itself`, `did_itself`), and is kept as the program told
  it in an `installed_program_item` audit event, whose summary is the tool or
  the kind of thing. What it has begun and not ended when the turn does is
  recorded as it then stood (`Worker::rest`) and settled as cancelled.
- **Record.** Each prompt is a provider attempt with `route_id`
  `installed-program`, whose `request` is what the program was handed, and
  `request.works_on` is set only for Claude Code when it reports a
  non-subscription setup and `program_setup` allows it. The program makes
  its own model calls out of the gateway's
  sight, so the turn has no `completion` event, and its
  `installed_program_turn` event says so. The usage of every model call the
  program reports is a row of `prompt_cache_observations`, and is summed, for
  a turn that failed or was stopped too; a completed round that reports none
  leaves the turn without a total.

### Codex

Codex (`installed_program/codex/`) is one `codex app-server` process for the
whole gateway, spoken to over stdio (`swage-codex`). A changed `command` or
`state_dir` starts another at the next use (`AppServerSupervisor::reconfigure`)
and leaves the former to the turns on it and to a sign-in begun with it, for up
to fifteen minutes, since only the process that began one can finish it.
`turn/start` names the model and carries the instructions on every turn, because
`thread/resume` ignores both on a thread Codex has loaded. It carries the turn's
effort too, and where the turn has none, the one Codex answered `thread/start`
with, or null: Codex keeps the last effort it was given, and answers
`thread/resume` with that. In its terms:

- `item/tool/call` runs one of the session's tools as a native call does,
  questions included. Tools under `require_approval` are offered.
- `item/commandExecution/requestApproval` is reviewed as a `shell` call. Where
  the command would leave Codex's sandbox, it needs the resource `unconfined`
  besides, which is asked for each time however the shell stands, unless the
  run has it, as one whose sandbox is off does. The request does not say
  whether it would, so the model's own call is read from the
  thread's raw events (`installed_program/codex/limits.rs`, `experimentalRawEvents`); a command
  whose call is not known counts as leaving. `item/fileChange/requestApproval`
  is reviewed as every file tool the patch amounts to, because Codex applies a
  patch whole: `file_edit` with the changes that alter an existing file's
  text, `file_write` with those that create, delete or move a file, and both
  for a move that also alters the text. `HostedTurn::review` allows it
  only where each part is allowed, and declines it unasked where any part is
  refused; otherwise each part that asks raises its own question. The answer
  to Codex is always a plain `accept` or `decline`: remembered answers are
  Swage's.
- Each such request passes the turn's call hook first (plugin `tool_call`
  hooks and the steps before tool dispatch), then the gates, then the
  `PreToolUse` hooks. Codex can only act as it proposed, so a request the call
  hook would change is declined. None of these sees a command or patch that
  Codex runs without a request.
- What a request needs beyond the session's own is settled by the rule under
  [what a run may use](agents-and-permissions.md#what-a-run-may-use), through
  `ProgramAction` (`turn/access/program.rs`), so it is had, taken, asked for or
  refused as for a `shell` call that names it, with the same
  `resource_decided` event (`tool` is the session's tool, `call_id` Codex's
  item):
  - Codex's model names folders for one command (`additionalPermissions`) or
    for the rest of the turn (`item/permissions/requestApproval`, from its tool
    `request_permissions`). Codex offers it neither unless
    `features.exec_permission_approvals` and
    `features.request_permissions_tool` are on, which they are wherever Codex
    has commands. A folder had either way is the run's from then on, and Codex
    adds it alone to its sandbox: a command needs to name it again unless it
    was had for the turn, and is then not asked about.
  - Codex opens a folder whole, but goes by the deepest place it was told of.
    So the answer for the turn also names what in the folder is open less far
    (`Confinement::untold_in`): the person's own folders in the home folder,
    one attached for reading alone. The answer to a command is a yes or a no
    with no place to say that, so a command is refused such a folder, before
    anybody is asked where that can be told, and its model is pointed to
    `request_permissions`.
  - A change names the folder of every path, move target and `grantRoot` it
    touches. The session has to be able to write each
    (`reach::may_write`, over the reach derived at that moment, and
    again once the person has allowed the change), because Codex applies an
    accepted patch whatever its sandbox says.
  - Network access for one command needs `unconfined`, since Codex cannot open
    the network and keep the gateway's port shut. For the turn it is refused.
  - Refused unasked: a pattern or a special path, a change whose files are
    unknown, and a place the profile hides, which Codex keeps shut until its
    next turn whatever it is granted. The session's `shell` can be given that
    one in the same turn.
- `Limits::note` identifies recognised sandbox refusals, whether
  or not Codex announced an item for it, `TurnAccess` reads its output as it
  reads the shell's and records each folder it lacked, and the
  `ResourceRefusal` is put to the model with `thread/inject_items`, as is that
  of a request that was refused. Codex places it after the command's output,
  but does not wait for it, so the model can take one step before it reads it.
- Only this turn's requests are served (`installed_program/codex/turns.rs`): those naming a
  Codex turn it started, or a turn whose `rootTurnId` is one of those, which
  is how the agents Codex spawns on threads of their own are known. Any other
  gets a JSON-RPC error and touches nothing of the turn. A request of a spawned
  agent still waiting when the turn's own model is done is one nobody waits
  for. When the turn ends, however it ends,
  `turn/interrupt` goes to every Codex turn still running, and
  `thread/backgroundTerminals/clean` to every thread in the same moment, so
  no thread waits on another; a thread that had a turn running is sent the
  second again once that turn is over, since an interrupted turn leaves its
  commands running. This goes on until every thread known has been asked,
  those of agents that start, or start and end, meanwhile included. A Stop
  sends them before anything is recorded. A refused request is sent again, up to
  four times. Codex names a turn in its answer to `turn/start` a moment before
  it begins it, and until it has said `turn/started` it refuses
  `turn/interrupt` as it does for a turn that is over ("no active turn"). That
  refusal is taken for the end of the turn only once `turn/started` has been
  read; before, the interrupt is sent again until Codex takes it, for as long as
  one request may take.
- `turn/started` on the turn's thread names the turn that was asked for as well
  as the answer to `turn/start` does, and a Stop goes by whichever comes first:
  it does not wait for the answer for a turn that Codex has said it began. A
  `turn/start` that Codex has yet to be sent is withdrawn by a Stop, and is
  never sent (`swage_codex::Withdrawal`).
- What Codex did not say that it stopped is recorded as
  `installed_program_not_stopped`, with its `turns`, `commands_on_threads` and
  `may_have_started_a_turn`. That includes what was going on when Codex itself
  went, since a command can outlive it. Where
  it is all stopped after that, `installed_program_stopped` says so. Codex tells
  of a command it ended in the words of one that failed, so what failed from the
  moment Codex was asked to stop, as what was cut off, is recorded as cancelled
  where Codex has said that nothing of its thread goes on. Otherwise, a gateway
  that is shutting down included, it is recorded as Codex told its end, or with
  `completion` `unknown` and a `note` that it may still be running.
- A `turn/start` that Codex does not answer in time fails the turn and is not
  sent again, since Codex may be at work on it. If the answer comes within ten
  minutes of the turn's end, the turn it names is stopped with the agents it
  started, and what they did joins the record. So is a turn that Codex named
  and had not begun when the Stop was given up.
- A Stop is heard while Codex is being started, and until the turn is recorded
  as completed: one accepted while the end of a reply waits on Codex ends the
  turn as cancelled, with its reply. The reply is written before the turn
  counts as completed, so a turn whose reply cannot be written fails.
- The ending of a turn cut short waits up to two seconds for Codex to stop.
  What Codex says meanwhile joins the turn: the last of its reply, its usage,
  and items first heard of then. What it says once the ending is written joins
  the record as it is heard. A gateway that is shutting down does not
  wait: where Codex has not stopped within a moment of the shutdown, what it
  has told by then and `installed_program_not_stopped` are recorded before the
  gateway is gone.
- A question that runs out of time ends the turn as interrupted, unless a Stop
  was accepted while Codex was stopping: the turn is then cancelled.
- An item on the thread of an agent Codex started is recorded under
  `<thread id>/<item id>`, since Codex can give items of two threads one id.
- Codex's error output goes to the gateway's debug log with stored secrets
  masked. Of a line on its output that is no JSON, only the length is logged.

What Codex may do without a request is `Confinement`
(`installed_program/codex/confinement.rs`), sent as `config` and a permission profile named
`session` when the thread starts or resumes:

- The profile's filesystem is a projection of the turn's one derivation of
  what its commands may reach (`GrantedReach`, `turn/sandbox_policy.rs`):
  write, read-only and masked paths, the deepest deciding, with a read-only
  grant over a write grant over a mask at one path. `program_reach` first adds
  what the turn's own sandbox does not have to be told: the whole machine for
  a run that has it, less the private places that wait for a yes. Codex takes
  `:root` as writable only with nothing narrower beside it, so with places
  held back the folders its user can write in are named one by one
  (`codex/whole_machine.rs`). The profile enables the network when `host_network`
  is true and `refused_ports` is empty, including when sandboxing is off.
  A listed service directory can contain a writable exception. With the
  network, a socket created there after the profile was built may be
  reachable for the rest of that turn.
- Three things are told to Codex otherwise than the reach has them
  (`places_told`), because its sandbox (read at 0.177.1) does not start where
  a denied place is named inside another or a single file is named writable,
  and opens nothing inside a denied place but a writable folder. A hidden
  place inside a hidden one is left out, a writable file is named `read`, and
  a read-only place inside a hidden one is left out and so stays hidden from
  Codex's own commands. The session's `shell`, which Codex is offered as a
  dynamic tool, runs in Swage's sandbox and reads it.
- Each of `shell`, `file_edit` and `file_write` is judged alone, as a confined
  call of that tool (`ToolDispatcher::review_action`) that the session offers:

  | `shell` | `file_edit`, `file_write` | Commands | Profile | `approvalPolicy` |
  |---|---|---|---|---|
  | refused | any | none | read-only | `on-request` |
  | allowed | both allowed | yes | writes | `on-request` |
  | allowed | one or both refused, none asked about | yes | read-only | `on-request` |
  | allowed or asked about | any of the three asked about | yes | writes | `untrusted` |

  Codex applies a patch without a request where the profile lets it write,
  except under `untrusted`, where every command and patch is a request. A
  read-only profile therefore brings every patch to be reviewed as its own
  tool.
- A write already covered by the sandbox needs no additional folder
  permission, even outside the workspace. Tool checks still apply.
  In an unattended turn an unanswered review leaves a question with
  the person. Permission to run `unconfined` alone does not satisfy a
  separate tool review.
- Where a paired remote device runs the session's tools there is no reach on
  this machine, and Codex gets none of its own actions.
- Codex's web search, apps and plugins are off, since no request is made for
  them; its image viewer is on only where `shell` is allowed without a
  question. Its commands get the variable names `constructed_environment`
  gives a sandboxed command.
- Codex ignores `config` on a thread it has loaded, so the tools and settings
  are part of the setup (`opens_with`) and a change in them starts a new
  thread. So does a new app server, as after a gateway restart
  (`AppServerClient::has_started`), since a resumed thread cannot be asked for
  the raw events the record needs (below). A response that does not name the `session`
  profile as active fails the turn before anything is sent to the model.
- The profile is fixed for the turn, since Codex takes no narrower one while a
  turn runs. When `SandboxGrants` changes, the `Confinement` is derived again
  (`lost_access`): one that closes a place or the network the profile leaves
  open to Codex's commands, or that has the person asked about something Codex
  does without a request, stops Codex and fails the turn (`AccessWithdrawn`),
  between two requests to Codex as during one. Any other change is in the
  profile of the next turn. Until then a folder the run
  took through the session's `shell` is Codex's as soon as its model names it.

`require_approval` is empty by default, so by default only a request to
leave the sandbox asks.

Codex's own commands, file changes and other actions, and those of the agents
it starts, are tool calls of the turn (`installed_program/codex/items.rs`). The model calls of
those agents are recorded as the turn's (`installed_program/codex/calls.rs`) and are in its
cost, and not in its token counts. An agent's model is the one the `subAgentActivity` item on
the thread that started it names, or a later `model/rerouted` on its own turn; with neither
it is recorded empty. A turn with an agent that did not end as `completed` has no total, since
a model call cut off partway is reported by nobody. As Codex interrupts a turn it sends a
thread's last count again, which is not another call.
Codex announces no item for a command its sandbox stopped as it started, so
threads are started with `experimentalRawEvents`, and a call its model made
that was answered with no item announced is taken from those
(`installed_program/codex/work.rs`): a command or a patch is a failed call of the turn, with
what Codex's model was told as its result, and any other is in the audit
record alone. Where a Codex sends none of these events, the turn's record
says what it lacks (`turn_record_degraded`).
In the `installed_program_item` event of what had started and not finished
when the turn ended, a command left running or cut off by
Stop has `status` `inProgress`, and under `output` what Codex's model had been
told of it.

`account/read` names what Codex is signed in with, which the sign-in state
gives as `account.kind`. An access token in `CODEX_ACCESS_TOKEN`, where
the gateway is started with one, is used in place of Codex's sign-in, and is
masked from before Codex starts. Codex
uses no key such as `OPENAI_API_KEY` from its environment, whether or not it is
signed in, so none is kept from it.

GPT/Codex-family models are also reachable by API key through an `openai`
provider, over whichever of OpenAI's APIs the endpoint answers: choose **Make
default** on the model's row there. A Codex sign-in supplies no credential for
these routes.

### Antigravity and Claude subscription

Antigravity and Claude Code are started once for each prompt:

- `link.rs` serves the session's tools over MCP (Streamable HTTP, single JSON
  answers) at a loopback port with a bearer token, both made for one run of the
  program. The server is named `session`. Calls known to be observations
  can run together, and every call still open when the program fails is
  stopped with the turn.
- `claude.rs` runs `claude -p` with `stream-json` output, `--tools ""`,
  `--strict-mcp-config` and `--setting-sources ""`. With `program_setup` on,
  the part of the person's `settings.json` (in `CLAUDE_CONFIG_DIR`, which is
  passed on to the program, or else `~/.claude`) that connects the program
  to its model goes in by `--settings` (`OwnSetup`, which names the settings
  and variables handed on; anything else in the file stays out of the turn),
  for the turn, `auth status` and the list of models alike. That part, the
  instructions and the MCP configuration are passed in files of mode 0600 under
  `program-runs/` in the data root, removed after the run, or as the gateway
  starts where it was cut off in one. A key in that part is masked like a stored
  secret (`Launcher::conceal`), in what a sign-in check or a model listing
  answers too: `claude::secrets_in` knows one by its name (variables, headers,
  each cookie, query values, JSON members), by its place in an address, with a
  scheme or without, by a run of 16 or more letters and digits, or by three or
  more groups of four or more, as in a UUID. The path of a file a key is in,
  such as `AWS_WEB_IDENTITY_TOKEN_FILE` holds, is not masked. A key that a
  helper command prints or a wrapper script sets is not known.
- `antigravity.rs` speaks the Agent Client Protocol to `agy acp --sandbox`
  under `--cli_dir_name swage`, whose settings
  (`~/.gemini/antigravity-cli/swage/settings.json`) have it ask leave for every
  action. `agy` ends a tool call after three minutes but waits any length for
  leave, so a session tool is run while leave is pending and its result handed
  over when the call comes (`ToolLink::run_ahead`). `run_command` is reviewed as
  `shell`, `read_file` as `file_read`, `write_file` as `file_write` and an edit
  as `file_edit`; anything else is declined, and so is every action where the
  session's tools run on a remote device.
- Neither program can name a folder it lacks. Claude Code's model names it in
  `needs` on the session's tools, which are all it has. Antigravity's file
  actions say their paths, and that names them; its commands can only ask to
  leave its sandbox (`BypassSandbox`, which needs `unconfined`), so a command
  that needs one more folder is run with the session's `shell`. If the run already
  has `unconfined`, Swage need not ask for it. A recognised sandbox error
  is recorded as a refusal, but the protocol
  gives no way to tell its model why.
- Swage gives Antigravity's sandbox its folders and nothing more: what it
  shows of private places and the network is Antigravity's doing.
  `PermissionPresetResponse::Current` names such a program
  (`SelfConfiningProgram`), and the conversation's **Permissions** control
  says what it does not hold.
- Sign-in: `GET` of the provider's sign-in state runs `agy login --status` or
  `claude auth status`, with the settings of a turn. Starting a sign-in or
  signing out through Swage is refused.
- `account::ensure_allowed` checks the sign-in before a turn. A missing or
  unreadable sign-in gives no turn. Antigravity needs Google OAuth.
  Claude Code's `authMethod: "claude.ai"` with `apiProvider: "firstParty"`
  gives `account.kind: "subscription"` regardless of `program_setup`.
  Another recognised setup gives `account.kind: "own_setup"` and
  `account.named`. It gives `not_on_plan` and refuses the turn unless
  `program_setup = true` on a `claude-subscription` provider, when the
  state is `signed_in`. Other protocols ignore the switch. Changing it
  with `settings` counts as a change to limits.
  The programs are started with
  `CommandPlacement::OperatorAccount`, which leaves out
  `sandbox.environment_passthrough`. A Google sign-in that pays by use through
  a Google Cloud project is not told apart from one on a plan.
- Model listing: `agy models`, or Claude Code's `initialize` control request,
  which calls no model. Read on request only, not in the hourly refresh.

## Provider credentials

A provider entry in `config.toml` has two credential fields
(`ProviderEndpointConfig` in `swage-config/src/model.rs`):

| Field | Resolution | Audit/redaction |
|---|---|---|
| `api_key_secret_ref` | Resolved through `SecretManager` using `secret://{backend}/{id}` | Secret-access audit; active values redact captured provider requests and provider-attempt errors |
| `api_key_env` | Direct `std::env::var` read when the provider runtime is built; legacy path with a warning | No secret-access audit or value-based redaction; pattern-based safety filtering still applies |

`read_provider_api_key` in `swage-gateway/src/startup.rs` checks
`api_key_secret_ref` first; if absent, it falls back to `api_key_env`. The
resolved secret must have `material_kind` `"provider_key"`. OAuth-token
records are not provider-key secrets. The gateway's start, a settings save
and a listing read (from Settings or the hourly refresh; the read made as
the gateway starts belongs to the start) each read a provider's key once,
through a `ProviderKeys` (`swage-gateway/src/provider_keys.rs`) the
operation holds: every model's adapter, the voice provider and the listing
request share that read, so a listing of hundreds of models makes one secret
access per operation. Two providers naming one governed secret share its
read however they spell the reference, and a read that failed is not kept:
the next part of the operation that asks reads it again. Before a catalogue
change builds the providers, any governed secret the operation read that has
been rotated, revoked or restored since — by the change's own credential
writes or anywhere else — is read again, alone
(`ProviderKeys::forget_changed`, which reads the secret's record and not its
value); the operation's other keys are kept. Each operation's keys are
dropped with it.

A provider configured with a key that cannot be read — a secret revoked,
missing or not a provider key, a file or variable absent — is built to
refuse every request with that reason and sends nothing; only a provider
configured with neither field is the keyless endpoint it names. The voice
provider on such a key answers that voice is unavailable, naming the reason.

The gateway records what each running provider was built with for its key:
a fingerprint of the key, never the key, or that it could not be read
(`KeysBuilt` in `provider_keys.rs`). Rotating, revoking or restoring a
governed secret through `/api/secrets/{id}/rotate`, `revoke` or `restore`
builds again, before the route answers, the running providers that send it,
holding the lock every configuration change holds. The change and that
rebuild run on a task of their own, so a request dropped meanwhile, or a
change that commits and then fails, as on a failed audit write, is still
followed. The voice provider is built again only where it sends that
secret, so another provider's key leaves it, and its observed speech state,
as it is.

Each hourly listing sweep reads a provider's key again before its listing
where the secret has changed since the sweep read it, and ends by building
again every running provider whose key now reads otherwise than it was
built with, through the reads the sweep already made: a key that could not
be read and now can, one that no longer can, and one changed where the
gateway does not see it, such as a file-backed secret's file edited in place.
Such an outside edit therefore reaches the running
providers at the next sweep, a settings save or a restart, whichever comes
first. A sweep stopped by shutdown builds nothing. A settings save that
writes its configuration installs the change on a task of its own, so a
caller that stops waiting, or a later write that fails, such as the
listings file, leaves nothing written that the running providers do not
follow.

A turn under way holds a provider handle that follows a key's change: its
first model call after the providers were built again for a key is served by a
provider resolved afresh, so a key revoked or rotated during a turn is not
sent from that turn's next model call on (`KeyFollowingProvider`). A model
call already sent completes with the key it was sent with. The call is
refused, and nothing sent, where the endpoint is no longer that of a provider
entry in the running configuration or in a topic's or agent's `config.toml`:
"The provider address or key has changed. Save the provider and try again."
Listing models with a stored key makes the same check and answers
`validation_error`.

For credentials sent over `http://` to a non-loopback address,
`plaintext_credentials` applies to provider requests and model discovery.
A credential is a configured key or one the base URL carries
(`call_wrapper::address_carries_key`): a user or password, a query value
of at least eight bytes (`SHORTEST_MASKED`), or a path segment with an
ASCII-alphanumeric run of twenty or more (`SHORTEST_PATH_KEY`) holding at
least one digit and one letter. A route such as
`deployments/gpt-4o-mini` carries none, though `address_credentials`
still masks it where it is recorded.
The provider form under **Settings → Providers** exposes the policy as
**Plaintext credentials**.

- `warn` (the default) records the warning once in the audit trail
  (`provider_credential_exposure`) and sends the request. If the audit
  record cannot be written, the gateway logs the warning and still sends
  the request.
- `refuse` blocks the request and records the refusal once.
- `allow` sends the request without a warning.

### Secret manager and backends

A secret's `backend_kind` names where its value lives; resolution reads the
backend on every call, so material that changes underneath is current at the
next access.

| Backend | `backend_kind` | Value source |
|---|---|---|
| Managed | `managed` | Encrypted at rest in the gateway's SQLite store |
| Environment | `env` | `external_reference` names an environment variable |
| File | `file` | `external_reference` names a file path; `metadata.json_pointer` (RFC 6901) optionally selects one field of a JSON document |
| Command | `command` | `external_reference` is a shell command line, run on the gateway's host (`secret/other_store.rs`), whose output less its line ending is the value; `SWAGE_LOGIN_ID` identifies the entry and `SWAGE_LOGIN_NAME` names the secret |

Startup normally creates or reuses `<data-root>/secrets/managed-secret.key`
for managed-secret encryption; `SWAGE_MANAGED_SECRET_KEY` can supply the key
instead. Preserve the encryption key with the database in backups: a different
key cannot decrypt stored credentials. Never include the key's contents in
logs or documentation.

### Masking registered values

`SecretManager::known_values` reads active secrets except those with backend
`command`, for which it retains the last reading. The resulting set is
masked as `[REDACTED_SECRET]` in every record, every
conversation event (streamed text, reasoning and tool arguments included) and
every JSON answer under `/api/` except those under `/api/secrets`,
`/api/recovery` and `/api/settings` (`RegisteredSecretValues` in
`swage-core/src/secret_masking.rs`). It is no promise about logs, and is
separate from the pattern-based filtering of tool results. The gateway reads
the initial set before recording starts. [Command-backed values](#another-password-store)
are read separately in the background. A secret that cannot be read keeps the
last value read for it and leaves the others alone. `store_value` holds a new
value in the set from before the store is written. Readings are ordered by
when they began, so one that a change or a newer reading overtook never drops
a stored value, nor calls a secret unreadable that has been given a value since.
`keep_given` keeps a value supplied to a program or tool masked until the
process ends, except for [one-time codes](#fetching-one-from-a-program). A value under four characters
(`SHORTEST_MASKED_SECRET`) is not masked, because it occurs by chance in
ordinary text.

A value is found where the whole of it is, so text is masked before it is cut
short, or cut clear of the values with `value_across`. A tool that cuts has no
values, since it can run in a sandbox or on a device. It puts what stood around
each cut in its result (`TextAroundCuts` in `swage-protocol`), and
`GatewayExecutionStrategy` moves the cuts and takes that out before anything
else reads the result (`tool/cut_edges.rs`). Text returned in part by a new
tool needs the same: `note_cut`, or `text_page`, which calls it.

`GET /api/secrets` answers with `problems` beside `secrets`: each active
secret that is `unreadable` or `too_short_to_hide`, with `secret_id`, `name`
and a `detail` for the person. Secrets owned by `harness` are left out, since
an installed program that nobody has signed in to has none to read. Settings
→ Logins shows them (`StoredSecretProblems.svelte`).

### File backend

The file is re-read on every resolution. When `json_pointer` is absent, the
whole file (trimmed) is the value. When present, the file is parsed as JSON
and the pointer selects the field — a string value is used directly; any
other JSON type is serialised. The file's modification time is recorded as
the observation stamp.

### Registering a file-backed secret

Create the secret with `POST /api/secrets`:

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

The JSON file must contain the provider API key in its `api_key` field.

The request fields (`CreateSecretRequest` in `secret.rs`):

| Field | Required | Purpose |
|---|---|---|
| `name` | Yes | Human-readable label |
| `material_kind` | Yes | What the secret is — `"provider_key"` for provider credentials |
| `owner_kind` | Yes | Who owns it — `"operator"`, `"harness"`, etc. `"agent"` is the gateway's mark on a secret an agent stored, and is refused from anyone else with `validation_error` |
| `backend_kind` | Yes | `"file"`, `"env"`, `"command"` or `"managed"` |
| `scope_kind` | Yes | Scope category — `"provider"`, `"plugin"`, `"site"`, `"global"`, etc. `"provider"` keeps the key from plugins and websites and does not hold it to the provider in `scope_id`: every provider entry that names the reference sends it |
| `scope_id` | For `site` | Scope within the category. For `site`, the site's address alone (`https://example.org`), stored as its origin; anything else is refused with `validation_error` |
| `external_reference` | For `file`, `env` and `command` | File path (for `file`), env var name (for `env`) or command line (for `command`) |
| `metadata` | No | Backend-specific; `{"json_pointer": "..."}` for `file` |
| `value` | For `managed` | The secret material, never blank; for `totp_secret`, base32 of at least 16 characters, and for `ssh_key`, a private-key PEM block |
| `details` | No | What is kept with a login (`LoginDetails`): `purpose`, `username`, `agents`, `waits_for_yes`, `kept_until` |

The response includes a `reference` field (`secret://file/{id}`). Point the
provider entry's `api_key_secret_ref` at this reference:

```toml
[providers.entries.my-provider]
protocol = "openai"
api_key_secret_ref = "secret://file/<returned-id>"
```

### Registering a managed secret

Settings → Providers creates a managed secret for a new pasted key, at
`scope_kind` `global` with no `scope_id`: it is offered to every provider and
a person may grant it to a plugin. The API route is `POST /api/secrets` with
`backend_kind: "managed"` and the provider API key inline in `value`:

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

Replace the placeholder. The response's `reference` is used verbatim for
`api_key_secret_ref`. Create echoes the submitted value in `revealed_value`;
keep that response out of logs and reports. An agent's call is answered
without it.

`POST /api/secrets/{id}/rotate` (`RotateSecretRequest`: `value?`,
`external_reference?`, `metadata?`) holds the secret to what creation
checks (`validate_backing` in `secret.rs`) and changes nothing where it
refuses. A `managed` secret and a login with `in_own_store: true`
require a non-empty `value` that suits the `material_kind`. A login saved
through `[logins]` refuses a change of `external_reference` and can be
replaced only while all three commands match. A directly registered
`env`, `file` or `command` secret refuses a `value` and keeps the
`external_reference` and `metadata` the request leaves out. `POST
/api/secrets/{id}/revoke` and `/restore` take the secret out of use and put it
back.

`PUT /api/secrets/{id}/details` (`ChangeSecretRequest`: `name`, `details`)
replaces the name and every detail, recorded as `changed` with both states.
The optional `X-Swage-Secret-Version` header carries the previous
`updated_at`. A mismatch refuses the write. The separate Add forms send
`X-Swage-Separate-Login: 1` on `POST /api/secrets`, so a creation that would
answer a waiting request is refused at commit.
`DELETE /api/secrets/{id}` removes the row and its value, recorded as
`removed`, and answers a `SecretRemovalResponse`, whose `value_left_in` says
where the value still is for a secret read from the environment, from a file
or with a directly registered command. It also names the password store
entry when the commands have changed or removal is unconfirmed. A detached
entry has a `left_in_own_store` problem with its own `secret_id` absent
from `secrets`. A person's `DELETE` on that id clears only the notice.

`POST /api/secrets/generate` (`GenerateSecretRequest`: `name`,
`material_kind`, `owner_kind`, `scope_kind`, `scope_id?`, `length?`,
`metadata?`, `details?`) uses the same storage rules as creation with
`backend_kind: "managed"`, including [another password store](#another-password-store)
for logins. It answers `201` with a
`SecretResponse`. `length` is the total length, default 32; above 1024
(`MAX_GENERATED_SECRET_LENGTH`) it is refused with `validation_error`
("generated secret length must be at most 1024 characters"), and below the
kind's minimum it is raised to it. By `material_kind`: `token`,
`provider_key`, `channel_token`, `device_credential` and `plugin_secret` are
`swg-` and lower-case hex (minimum 20); `password` is `Pw!` and hex
(minimum 19); `totp_secret` is base32 with no prefix (minimum 20). Any
other kind is refused.

### Where a tool may use a secret

A tool that takes a secret by reference lists the parameter in
`Tool::device_secret_keys` and says where the value would go in
`Tool::secret_destination`; `browser_act` does both for `text`, and its
destination is the document holding the field `ref` names. The gateway
(`GatewayExecutionStrategy::secret_use`) resolves a reference for that
origin alone, through `SecretManager::resolve_for_site`, and refuses the
call before anyone is asked where the secret's scope does not cover it:

| Secret | Origins it is handed to |
|---|---|
| `scope_kind` `site` | The one in `scope_id` |
| `scope_kind` `global` | Any |
| Any other `scope_kind` | None |
| `material_kind` in `KINDS_SWAGE_PRESENTS` (`provider_key`, `channel_token`, `device_credential`, `shared_token`, `plugin_secret`, `oauth_access_token`, `oauth_refresh_token`), at any scope | None |

A `totp_secret` is resolved for a site as the code that holds then
(`secret/one_time_code.rs`, RFC 6238), and the key itself is handed to
nothing.

An origin is scheme, host and port. A call names one secret at most. A tool
that names no destination has no reference resolved. A reviewed call is bound
to the secret and origin the person was asked about (a `secret` question) and
is refused if the page has left that origin; the browser checks the field's
own `location.origin` again as it types. A use is audited as `accessed` with
`site`, and a refusal as `access_failed` with `reason` `outside_scope` and
`site`, or `revoked_or_inactive` and no site, in the event's
`metadata.detail`. A page that has moved on within the secret's scope is
refused with no event for the secret.

### Logins

A login is a row of `secrets` whose `material_kind` is not in
`KINDS_SWAGE_PRESENTS` (`secret::is_login`). There is no second store. Settings
→ Logins (`LoginsPanel.svelte`) shows them all, and what is shown beside a
value is `LoginDetails`:

| Detail | Meaning |
|---|---|
| `agents` | Ids of the agents that may use it. Absent, any agent may, as far as its preset goes; an empty list lets none. Logins carried from 0.4.0 have no agent list. Under `workspace` they need approval unless questions are skipped or permission has already been given |
| `waits_for_yes` | The person is asked before an agent uses it, except under `unrestricted` or with questions skipped, including scheduled runs. Neither overrides exclusion from `agents` |
| `kept_until` | `{kind: "date", at}`, `{kind: "conversation", session_id}` or `{kind: "schedule", schedule_id}`. The login is refused from its end on (`SecretManager::active_secret`), and `login::spawn_removal_loop_until_cancelled` checks for removals every minute. `ended_at` keeps that it has ended, so a conversation reopened or a schedule run again by hand brings none back. Changing the end to one still to come does. A provider's key that ends leaves the running provider |

`last_used_at` is written where a value is read to be used. New names must be unique
among logins without regard to case. Duplicate names can survive an upgrade.
`login::named` refuses both until the name is unique.
An agent changes neither `agents`,
`waits_for_yes` nor `kept_until` of a stored login, and removes only a secret
owned by `agent`.

Whether a run may use a login is `RunAccess::standing` on `login:<name>`
([what a run may use](agents-and-permissions.md#what-a-run-may-use)):
`login::add_to` puts each login's details into the account the rule reads. The
rule goes by the login's id: one stored later under the same name takes nothing
over, and a new name keeps what was allowed. Where the list of logins cannot be
read, the run has none, under every preset.

Marking a login with `waits_for_yes` counts in `times_marked`. It forgets every
remembered answer about the login and ends a running turn's hold on it. A yes
given after the mark counts. The mark count at the answer guards both
recording and delivery. A browser sign-in uses a `secret` question for
the login and origin, which grants no program access.

#### Fetching one from a program

`swage-login [--username] NAME` is the `swage` binary under another name
(`login/program.rs`). A leading `login:` introduces the name, so
`login:login:mail` names `login:mail` and `login::mail` names `:mail`.
It sends one `LoginFetchRequest` as a JSON line over the
Unix socket in `SWAGE_LOGIN_SOCKET` and prints the answer. A turn starts one
`LoginServer` (`login/server.rs`) with its first command, and the socket goes
when the turn does. Bubblewrap mounts the socket and the directory that holds
the command, which is put on `PATH`. A command run with no sandbox, and the
Python worker, get the same two through `ToolContext::program_environment`.
Commands on another device, and those a Codex, Claude Code or Antigravity
model runs under its own confinement, get neither.

`TurnAccess::admit_fetch` and `finish_fetch` check permission before and
after reading the store (`turn/access/logins.rs`). A disconnect or the end
of a one-command grant cancels a pending read. Nobody is asked
there: a login that waits for a yes is refused unless the call that runs the
program named it in `needs`. A login at the `site` scope, or any scope but
`global`, is refused. Each fetch is an `accessed` event whose
`metadata.detail` has `by` `swage-login`, `part`, `agent_id` and `turn_id`; a
refusal is a `resource_decided` event and is told in the `refused` field of
the result of the call whose program asked, which `SWAGE_LOGIN_CALL` names. One
from a program that names no running call, such as a Python program, is told
with the output that names the login. The refusal of a login
the agent may not use says that it exists. Masking a printed value requires a
registered value of at least four characters. A one-time code stays
registered through the turn and until ten minutes after the next code
takes its place.

#### Asking the person for one

The agent calls `login` with `action: "ask"`. It returns immediately.
The `login_requests` row holds the name, purpose, kind, user name and
site without a value. Only the person's client uses the following routes
(`THE_PERSONS_ALONE`).

`GET /api/login-requests` lists waiting requests in `requests`, oldest
first. Add `?session_id={session_id}` for one conversation. Use the entry's
`id` for the following requests. To store a login, send `StoreRequestedLoginRequest` as JSON to
`POST /api/login-requests/{id}/store`.

| Field | What to send |
|---|---|
| `name`, `material_kind`, `value` | Required non-blank strings. Login kinds include `password`, `token`, `totp_secret` (setup key) and `ssh_key` (private key). |
| `site` | Optional HTTP or HTTPS origin, e.g. `https://example.org`, with no credentials, path beyond `/`, query or fragment. Omitting it makes the login global, even if the request named a website. |
| `details` | Optional [login details](#logins) with optional `purpose` and `username` strings, `agents` (agent IDs), `waits_for_yes` (default `false`) and `kept_until` (default no expiry). Swage adds the requesting agent to any explicit list, even `[]`. Omit `agents` to let each agent's permissions decide. |

Success returns the settled `LoginRequest` with `state: "stored"` and
`secret_id`, without the value. Swage refuses missing or settled requests,
duplicate login names, credential kinds reserved for Swage, invalid key
material and an expiry already reached. To decline the request, use
`POST /api/login-requests/{id}/decline`.

A request is met by a usable login of its name and `material_kind` that the
asking agent may use, at the `global` scope or at the `site` scope for the
request's own `site` (`LoginRequest::is_served_by`). `request::settle_met` settles every
request so met whenever a login is created, generated, changed or restored,
unless a separate addition was requested. A login that leaves the agent out meets
nothing: the list gives it to the person as `already_stored`, with
`already_stored_fits` true, `POST /api/login-requests/{id}/allow` with
`{"secret_id": "<stored login UUID>"}` adds the agent to it, and the answer to `ask` does not mention it. A login of the name that is of
another kind or for another website is `already_stored` with
`already_stored_fits` false: `allow` refuses it, and the person's own entry needs
another name. The same agent asking again in the same conversation
makes the same request, which is from then on the later turn's: a Stop of that
turn ends it, and the answer goes to its chat and schedules. Where the original
work was stopped, or the agent asks with another `site`, `kind` or `username`,
the new request replaces the old one under a fresh id. The web UI takes what was
typed for the old one over to it (`login-drafts.svelte.ts`). Any change to a
stored secret is announced as `logins_changed`.

The conversation is then queued a message of platform origin with the login's
name, or word that it was declined (`resumption::take_up`). The message
carries the destinations and attendance of the inputs that turn admitted, so
the reply goes to the chats they came from and to whatever they named, and to
where its schedule sends output, though its history has been cleared since.
Whether a chat is still linked to the conversation is asked as the reply is
sent (`channel_gateway::reply_targets`). A
request made by a delegated agent or a workflow's worker belongs to the
conversation that handed the work on (`resumption::conversation_of`). The
message keeps the permission limits of the work that asked, and names every
turn and workflow run behind it, those of an earlier answer included
(`QueuedTurnOptions.resume_turns`, `resume_runs`).
A stop or a missing link in the chain prevents resumption through admission.
A Stop that lands later takes a waiting answer out of its queue, with a
`messages_removed` event, and stops a turn already running on one
(`resumption::stop_what_follows`). A workflow outlives a Stop of the turn that
started it, so the turns above the workflow are not in the chain. A turn whose
own agent, or a helper of it, stops the work it went on from is let go on, with
a `went_on_without_stopped_work` event, and what it asks for later no longer
hangs on that work.
A settled request answers `validation_error`. The settlement, any grant and
`pending_name` commit together. The gateway retries pending answers at
startup and every 30 seconds. The `login_answer_queued` receipt commits
with the queued input and prevents repeat delivery after consumption.
The question and answer events are `login_request_asked`,
`login_request_stored` and `login_request_declined`.

`SessionLogins.svelte` is the box in a conversation, over the composer where an
approval stands, and rereads the list on `session_updated`. The same
`LoginForm.svelte` is on the Logins page.

#### Another password store

`[logins]` (`LoginsConfig`) names `save_command`, `read_command` and
`remove_command`, all or none, which only the person sets. Where they are set,
a newly created or generated login is saved with the first and listed with
`backend_kind` `command` and `read_command` as its `external_reference`. Its
value is read at use and on restoration. At startup
`SecretManager::read_other_stores` runs in the background over active
`command` records. The first failed read ends the pass. Neither that value
nor later unread values are masked until read successfully. Listing the
secrets reads none, and `problems` names one by what
came of its last reading. Logins stored earlier stay where they are. One saved
before any of the three commands changed is not removed at its end:
`SecretListResponse.problems` names it as `left_in_own_store`. A command that
runs past its minute is killed with its process group.

`SWAGE_LOGIN_ID` is the entry id, initially the login id and fresh on
each replacement. `metadata.kept_with` records it and the id of a notice
written to `password_store_notices` before the save command starts. The
local write switches the pointer, ownership and grants together. Only
detached entries appear as notices. Confirmed removal clears the notice.
An interrupted save or unconfirmed removal leaves it for manual checking
without running another command on a later sweep or restart.

`publish_entry` first runs `read_command` for the new entry, under
`SWAGE_LOGIN_ID` and `SWAGE_LOGIN_NAME`, and refuses the save where it prints
something: the store files entries by name, and the save would write over the
one in use. Where it fails, the place may be empty or the store locked, so the
save is refused unless all three commands contain `SWAGE_LOGIN_ID`.
`metadata.kept_with.entry_name` keeps the name an entry was saved under, which
every later command for it is given, so a renamed login is still found. A login
registered with a command of the person's own keeps the same in
`metadata.registered_as`, set again when it is given another
`external_reference`. A `value` sent with a login read from elsewhere is
refused. After a replacement the old entry is removed only where the store is
known to keep the two apart: all three commands contain `SWAGE_LOGIN_ID`, or
the old entry could be read before the save, which goes only into an empty
place. It is left, with its notice, where another login was saved under the
same name.

### Codex auth store registration

At startup the gateway registers `<data-root>/codex/auth.json` under the file
backend as two records. The data root is `~/.swage` or `SWAGE_HOME`; the
normal path is `~/.swage/codex/auth.json`, not `~/.codex/auth.json`. A Codex
provider's `state_dir` replaces `<data-root>/codex`, and one changed while the
gateway runs is registered before Codex is next started. The app server runs with
this directory as its `CODEX_HOME`. Registration occurs whether or not a Codex
provider is configured, and does not sign in: sign-in is Settings → Providers,
or `POST /api/settings/providers/{id}/sign-in`.

The records select:

| Name | Material kind | JSON pointer |
|---|---|---|
| `codex.access_token` | `oauth_access_token` | `/tokens/access_token` |
| `codex.refresh_token` | `oauth_refresh_token` | `/tokens/refresh_token` |

Registration is idempotent: an existing active record for either token is
re-pointed at the current path. Registration precedes sign-in, so the file
need not exist yet. Both tokens resolve, audit, and redact through the
governed system. Each token read from any of the folders Codex has been given
since the gateway started stays masked until the gateway stops, since the
former app server may still finish a turn in the former folder.

## Surfaces

Surfaces are a session's work surfaces, assembled from ordered module
instances. Each surface belongs to one session (`session_id` on
`SurfaceResponse`; `surfaces.session_id` in storage, referencing
`sessions(id)` and cascading with the session) and carries its own module
list, annotations, and provenance. `GET/POST
/api/sessions/{session_id}/surfaces` list and create a session's surfaces.
`POST /api/surfaces/{surface_id}` with `{title}` (`RenameSurfaceRequest`)
renames one. No route deletes one: it goes with its session.

### Module maintenance

Read the module and its `revision` from `GET /api/surfaces/{surface_id}`.
Write through `POST /api/surfaces/{surface_id}/modules` with
`WriteSurfaceModuleRequest`.

- To append, send `{source}`. The default `kind` is `document`.
- To replace, send `{module_id, source, expected_revision}`. Set
  `expected_revision` to the revision you read. The server requires it
  when replacing an existing module.
- A successful write returns `{outcome: "written", module}`. If the revision
  changed, the server returns `{outcome: "stale", current}` without applying
  the edit. Review `current` before deciding whether to write again using
  `current.revision`.

A module a run delivered carries `delivery`, told apart by `by`:
`schedule_run` (`run_id`, `schedule_id`, `delivered_at`), `workflow_run`
(`run_id`, `effect_key`, `delivered_at`) or `turn` (`turn_id`,
`delivered_at`). A module written by hand has none. Each delivery appends a
new `document` module, and a later replacement leaves its `delivery` as it
was.

Move a module with `POST /api/surfaces/{surface_id}/modules/{module_id}/position`
and `{position}`. Position 0 is first and a position past the end moves
it to the end. The response is the reordered surface. Use
`DELETE /api/surfaces/{surface_id}/modules/{module_id}` to remove a module
and its notes. The response gives `deleted` and `annotations_removed`.
`POST /api/surfaces/{surface_id}/modules/{module_id}/restore`, without a body,
puts a removed module back with its notes, under the same ids and in its old
place among the modules that remain, from the `surface_module_deleted` audit
event. It returns the surface, and does nothing to a module that is there.

### The shared library

`POST /api/surfaces/{surface_id}/save` (`SaveSurfaceToLibraryRequest`: `name`,
`description`, `tags`) copies a surface's modules into a library entry and
records the origin topic (`origin_topic_id`, absent for the general scope).
The description is required — it is what an agent chooses by.
`GET /api/surface-library?tag=` is the catalogue (`LibraryListResponse`:
names, descriptions, tags, origin; no module content);
`GET /api/surface-library/{entry_id}` reads an entry with its module rows;
`PUT` (`UpdateLibraryEntryRequest`) changes the supplied fields of the
catalogue entry. Its optional fields are `name`, `description` and either
`tags` for whole-list replacement or `add_tags` and/or `remove_tags` for
individual changes to the current list, removals first. `DELETE` removes
the entry. Neither touches the surfaces added
from it, and `PUT` leaves the entry's saved modules as they are. A change
and its `surface_library_entry_updated` audit event are written in one
transaction (`SurfaceStore::update_library_entry`); the event's metadata
holds the entry's name, description and tags as they now stand and, under
`prior`, as they were. The store settles both from its own read inside the
transaction, so the record of a change that met another is still true. A
request that asks for what the entry already has writes and records nothing.

Creating a surface with `library_entry_id` set seeds it from the entry
(`library_entry_id`, `seeded_at`, and `seeded_from_name` on
`SurfaceResponse`). Seeding carries the saved content only when the
session's scope is the entry's origin (`seeding_for`: `origin_topic_id ==
session.topic_id`, `LibrarySeeding::WithContent`) — a topic's entry into
that topic, or a general-scope entry into another general session; every
other combination receives the shape with empty modules (`ShapeOnly`). The audit event `surface_created` records which under
`seeded_from.seeding`. The `seeded_from_name` persists even after the
library entry it was seeded from is deleted.

`GET/POST /api/topics/{topic_id}/default-surfaces` and
`DELETE /api/topics/{topic_id}/default-surfaces/{entry_id}` manage a topic's
default entries; the gateway opens them in every person-opened session of
the topic (sessions with origin `direct`). Schedule runs and other
automated sessions do not open default surfaces. General uses its own
defaults. `topics.tags` (`UpdateTopicRequest.tags`) are the
labels the `surface_library` tool orders the catalogue by for a topic's
sessions: it lists the whole library, the entries carrying one of the tags
first and each marked `carries_topic_tag`. Its `tag` argument lists one
tag's entries alone, and `entries_not_shown` in the result is the number of
entries that left out.

Library entries carry an `origin_topic_deleted` boolean, set when the entry's
origin topic is deleted. Deleting a topic keeps the entries saved from it
and other topics' default designations of those entries intact — the
catalogue marks the origin as deleted (`origin_topic_deleted: true`), and a
surface seeded from such an entry carries its shape only, because the
entry's content travels to no session once its origin topic is gone.

A save, change or delete broadcasts `ServerEvent::LibraryUpdated { entry_id }` on
the work-surface channel (`/api/work-surface/ws`), delivered like
`surface_updated`: identity only, no content. The frontend's surfaces store
answers it by refetching the catalogue, so the library page
(`/library`, `SurfaceLibrary.svelte`) and the surfaces pane's picker show a
new entry without a reload. From a session the page adds an entry through
the ordinary create route and navigates to the new surface; from the front
door, removal is available and adding a surface requires an open session.
An addition is kept in the drafts by session and entry
(`drafts.addition`), so an entry stays busy through a visit elsewhere, and
one that settles after the person has left the page is said beside its
entry in place of a navigation. `createSurface` on the store always gives
back the surface it made, and turns the list on show to that session's if
another's was. A `404` from the create route means the session is gone,
and goes to `onSessionGone`.
**Edit** on an entry changes its name, description and tags through the
`PUT` route, sending only the fields the person altered. The route takes
the tags as one whole list, so the form keeps the person's change as the
tags taken off and the tags added (`EntryEdit.removed`, `added`) and
applies it at the save to the tags the entry has by the later of the
catalogue's reading and the form's own last save (`updated_at`): a tag
somebody else added meanwhile is in that list and stays, and one added
after the page's last reading is not, so the whole-list write drops it. A
save gives the catalogue the entry as it was saved
(`refreshLibrary(known)`), so a change begun before the next read starts
from those tags. Tags are entered one at a time and kept whole
(`TagsField.svelte`), since a tag may hold a comma, and are shown in the
gateway's canonical form, trimmed and lower-cased (`tagAsKept` in
`tag-lists.ts`).

The page reads the open surface, the session's list of surfaces and the
catalogue again on a `lagged` signal and when the channel reconnects. A read
that failed is made again by itself, after one second and then at doubling
intervals up to thirty, unless the gateway refused the request.

What a person is writing in the surfaces pane or on the library's page is kept
until they save or drop it, or reload the page. A refused save leaves its
reason beside the text.

### Annotations

Annotations are notes hung on individual modules of a surface, anchored at
module grain — there is no per-surface or intra-module positioning.
`CreateSurfaceAnnotationRequest` takes `module_id`, `body`, and optional
`tags` for `POST /api/surfaces/{surface_id}/annotations`. To update, send
`{body, tags?}` to `POST /api/surface-annotations/{annotation_id}`. The update
replaces both fields, with omitted `tags` defaulting to an empty list, and
`edited_by` names who made it beside the note's `author`. The displaced text
survives in the audit event.

To close a note and keep it in the record, send
`POST /api/surfaces/{surface_id}/annotations/{annotation_id}/resolve`
without a body. It returns `SurfaceAnnotationView` with `resolved_at` set.
The working view hides resolved notes.

`DELETE /api/surface-annotations/{annotation_id}` removes the live
annotation and returns `{deleted: true}`. The
`surface_annotation_deleted` audit event retains `prior_body`, `prior_tags`
and the whole note as `removed`, from which
`POST /api/surfaces/{surface_id}/annotations/{annotation_id}/restore` puts it
back while its module is there. It takes no body and returns the
`SurfaceAnnotationView`.

### Surface addresses

`/conversations/{id}/surfaces/{surface_id}` (`Route.surfaceId`;
`conversationPath(id, surfaceId)` in `router.ts`) addresses an open surface.
`SurfacesPane` opens the routed surface once the session's list is loaded
and reports the surface the user opens (`onOpenSurface`) so the shell keeps
the URL in step; a deep link or Back restores the surface with the session.

`/library?session={id}` (`Route.librarySessionId`; `libraryPath(id)`) is the
library as opened from a session. `AppLayout` adds entries to that session
and returns to it from the address when the page holds no open
conversation, as after a reload. With a conversation open the library acts
on that one, and an address that names another session or none is replaced
in place with one that names it, so a reload acts on the same session.
With none open the router asks whether the named session exists
(`applyLocation`), and where it does not, or is deleted later
(`conversationDeleted`), the address becomes `/library` with the
not-found notice. **Sessions** in the rail leaves the library by the same
path as **Back to session**.

## Workspace relinking

When a workspace directory moves on disk, the attachment can be relinked to
its new path without detaching and re-attaching: `PUT
/api/topics/{topic_id}/workspaces/{workspace_id}/relink`
(`RelinkWorkspaceAttachmentRequest`: `path`). An attachment whose path a link
has since taken somewhere else is listed with `is_missing` true and that
place in `leads_to`; relinking to it accepts it. One the gateway could not
look at, for want of permission for example, is listed with `is_missing` true
and the reason in `path_error`: mend the access, not the path. An agent's attach or relink
waits for the person's yes in a session that reviews calls, even in a turn
nobody attends (`CallEffect::Admit`). It names the folder's own path. One
that leads to another is refused, naming it, before the person is asked
(`refusal_of_a_link` in `service/workspace_attachment.rs`). Relinking updates
only the path and clears the missing flag; the attachment's label, configured
permissions, trust state, and default status are preserved.

## Delivery targets

The output of a schedule, or of a channel's turn, can be routed to one or more
destinations through `DeliveryRoutingRequest`
(`swage-protocol::client::delivery`). A workflow takes none: its `deliver()`
reaches only the `webhook` and `surface` targets its script was granted. The
four target kinds:

| Kind | Fields | Destination |
|---|---|---|
| `channel` | `integration`, `account`, `conversation` | An external channel (Telegram). The development `dev_dm`/`dev_thread` integrations send nothing and record `not_sent` |
| `local_storage` | — | The gateway's local store, as a log record |
| `surface` | `surface_id` | For a workflow, a surface owned by a session in the run's topic. For a schedule, a surface owned by the session it continues, given through the HTTP routes: the `schedule` tool takes no `surface` target. |
| `webhook` | `url` | HTTP `POST`. Schedules and chats send `session_id` (UUID or null) and `content`. Workflow `deliver()` sends `effect_id` (UUID), `content` and `metadata`, with the same UUID in `Idempotency-Key`. Both expect 2xx within 15 seconds |

`store_local_output` on the routing request adds a `local_storage` target
alongside any explicit targets, so the output is always retained locally
when set.

`ScheduleRun.deliveries` gives what each destination of a run has received
(`RunDelivery`: `position`, `target`, `status`, `problem`, `at`, `partly_received`
where a long Telegram message stopped part-way, and `next_to_send` where a
request that names no destination would send). One row for each destination is
written to `schedule_deliveries` with the content before anything is sent, and
kept as the sending goes (`schedule/delivery.rs`). `status` is one of:

| Status | Meaning |
|---|---|
| `waiting` | Not sent yet |
| `sending` | On its way |
| `sent` | Received |
| `not_sent` | The destination takes no messages |
| `failed` | Refused, or never reached |
| `uncertain` | Sent with no answer to say whether it arrived: the connection broke or timed out, a proxy answered 504, or the gateway stopped first |

`Schedule.undelivered` names the latest run that tried to send anything if a
destination on the current schedule is `waiting`, `failed` or `uncertain`. A
run keeps its original targets. Runs that have ended, with their deliveries,
are deleted once older than `[scheduling].run_history_max_age_days` (90) or
beyond the newest `run_history_max_per_schedule` (500) of their schedule.
`POST /api/schedules/{id}/runs/{run_id}/send` sends the kept content to each
`waiting` or `failed` destination, going on from the last part received, and
answers with the run. An `uncertain` destination is sent to only by a request
made when nothing else is left, or by one that names it: `{"destination":
<position>}` (`SendRunAgainRequest`) sends to that destination alone, whatever
else is outstanding. The request answers `delivery_failed` where a
destination, or the one named, still lacks the output or may, and
`validation_error` where nothing is left to send there.

Sending ends when the gateway begins to shut down, when the agent that asked is
stopped, and, for a run sending as its last work, when the run is over, as
deleting its conversation makes it (`delivery::Until`). It is asked before each
destination and each part of a Telegram message: the request already made is
answered and recorded, and what is left stays `waiting`. Shutdown waits up to
15 seconds for that answer (`AppState::drain_sends`).

The receipts settle what a run came to where nothing else could be written. A
run whose output every destination has is `completed`, though its conversation
was deleted or the gateway stopped before it was marked so. A run sending word
of its own failure keeps that failure as its `error_message`, and that the
trouble was told is recorded in the same write as the receipt. A run that
failed only because its output could not be sent becomes `completed` once all
of it has arrived. The `schedule` tool's `list` answers with `linked_chats`,
each with a `target` that can be given in `routing` as it stands.

For a schedule's HTTP request, set `routing.deliver_to_origin: false`
when supplying a routing object. `DeliveryRoutingRequest` defaults it to
`true`; schedules have no origin, so target resolution otherwise fails
even with explicit targets. The `schedule` tool supplies `false` when
the field is omitted.

### No-delivery records

When a schedule run produces no output delivery, the channel gateway
records a no-delivery entry (`channel_gateway::record_no_delivery`) with target `{"kind": "no_delivery"}`, status
`"not_delivered"`, and the reason as the error field. These outcomes
produce this record:

| Outcome | Run state | Reason recorded |
|---|---|---|
| Gate skip | `skipped` (`skip_reason: gate`) | "schedule gate decided no work was needed"; the gate model's reasoning is in the run's `gate.reasoning` |
| Overlap skip | `skipped` (`skip_reason: overlap`) | "a previous run of this schedule was still in flight" |
| Script skip | `skipped` (`skip_reason: script`) | "the schedule's script found nothing to do" |
| The script or the agent wrote nothing to send | `completed_empty` | "the run wrote nothing to send" |
| Script stopped | `stopped` | Who or what stopped it |
| Failure before delivery | `failed` (`error_message` set) | The failure message from the run body |
| Conversation or topic deleted under the run | `failed` (`error_message` set) | "The conversation this run was working in was deleted." (`swage-storage::sqlite::schedule::end_open_runs`, in the deletion's own transaction) |

`SkipReason` (`swage-protocol::client::schedule`) is the enum behind the
first three. A run that fails after delivery has already been attempted does
not receive a no-delivery record — `delivery_attempted` on the failure
controls this (`schedule.rs`).

### What a chat is sent

A message from a channel runs as a turn of its own or, where the session is
busy, waits in its queue. Either way the chat is sent what that turn came to,
read from the turn itself (`channel_gateway/reply.rs`, `Reply::of`): its reply,
or word that no answer came, with the reason where one is known that means
something outside Swage. The delivery is recorded under that turn. A queued
message refused on admission is told of under its own turn, while the rest of
its batch is answered. A turn whose delegated work goes on after a restart
sends nothing: the turn that takes up the results answers.
`ChannelInboundResponse.answered` tells the development routes' caller whether
`response` is the agent's answer.

## Devices

A device registers once, naming the gateway secret its credential resolves
against and the workspace it operates in, then dials into the gateway over a
persistent connection. Nothing listens on the device: the device opens the
connection, advertises what it can run, and the gateway invokes operations
back over the same socket. `swage device connect` runs a machine as a device.

A session's tool calls go to a device only where its stored metadata holds
`device_id` or `execution_backend`. No route, tool or setting writes either,
so connecting a device moves no session's work to it.

### Registration and pairing

A device can join in two ways: direct registration or pairing.

**Direct registration** — `POST /api/devices/register` with the device
identity, the gateway secret its credential resolves against, and the
workspace it operates in.

**Pairing** is a seven-step alternative. Steps 1 and 2 happen on the
gateway host; steps 3 and 5 are API calls made from the gateway host, or,
when the gateway is bound beyond loopback, from a client holding its access
token (see [Access gate beyond loopback](#access-gate-beyond-loopback));
steps 4, 6 and 7 happen on the device machine.

1. **Create the token file on the gateway host.** Write a plain-text file
   holding only the shared token value (the file is trimmed on read, so a
   trailing newline is fine):

   ```bash
   # On the gateway host
   mkdir -p "$HOME/.swage/device-tokens"
   head -c 32 /dev/urandom | base64 > "$HOME/.swage/device-tokens/workshop.token"
   ```

2. **Register the token file as a secret.** `POST /api/secrets`:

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

   No `metadata` or `json_pointer` — the entire file is the token. The
   response carries a `reference` field (e.g. `secret://file/<id>`) used
   in the redemption step below.

3. **Issue a pairing code.** `POST /api/onboarding/devices/pairing-codes`:

   ```json
   {
     "expires_in_seconds": 600
   }
   ```

   `expires_in_seconds` is optional (default 600 — ten minutes). The
   response carries the `pairing_code` and `expires_at`.

4. **Create the device workspace.** On the device machine, ensure the
   workspace directory exists:

   ```bash
   mkdir -p "$HOME/projects"
   ```

5. **Redeem the code.** `POST /api/onboarding/devices/redeem`, using the
   `reference` from step 2 and the device's absolute workspace path:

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

   This registers and trusts the device in one step. `label` (optional) and
   `kind` (defaults to `"attached_device"`) can also be included.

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

7. **Connect.** Run the device:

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

In both paths the `kind` field defaults to `"attached_device"` and names the
device type: `attached_device`, `docker` or `ssh`, and any other is refused
with
422. `"local"` is refused too: a local device has no remote producer to
     register. Direct registration also takes `workspace_roots`, which
     redeeming a code does not. The same constraint applies to recovery
     imports, so the remote-device registry never holds a local entry. What a
     device can run is not registered — the device advertises its capabilities
     each time it connects.

### The connection

The device dials `GET /api/devices/connect` (WebSocket). The handshake:

1. The device sends a `Hello` frame: `device_id`, `shared_token` (resolved
   against the secret named at registration), `label`, and `capabilities`
   (the tools it can run).
2. The gateway validates the credential and answers `Welcome` (with
   `heartbeat_interval_secs`) or `Rejected` (with a message) and closes.

After the welcome the connection carries these frames:

| Direction | Frame | Purpose |
|---|---|---|
| Gateway → device | `Operation` | Run `tool_name` with `params` in `context`; carries a `correlation_id` |
| Gateway → device | `Cancel` | Stop the operation `correlation_id` if still running |
| Device → gateway | `Result` | Operation `correlation_id` finished with `output` |
| Device → gateway | `Failure` | Operation `correlation_id` failed with `message` |
| Device → gateway | `Cancelled` | Operation `correlation_id` was stopped |
| Device → gateway | `Heartbeat` | Sent every `heartbeat_interval_secs` (default 10 s) |

All frames are tagged by `kind` (snake_case).

### Cancellation

When a turn is cancelled, the gateway sends `Cancel` for each in-flight device
operation. The device also stops every running operation when its connection
ends. For the `shell` tool, on a device or locally, cancellation kills the
entire process group (`SIGKILL` to `-pid`), stopping the command and every
descendant still in that group. A process that left the group, as `setsid`
does, is not stopped.

### Presence

Presence begins when the gateway accepts the device's hello: the gateway
records a heartbeat at the accepted hello, marking the device `connected`
before the welcome is sent. Subsequent heartbeats (sent every
`heartbeat_interval_secs`, default 10 s, as the welcome tells the device)
keep the device connected. The gateway marks a device `stale` after 3× the
heartbeat interval without a heartbeat, and `disconnected` when the
WebSocket closes.

The operator can close a device's connection from the gateway side with
`DELETE /api/presence/devices/{id}`: 204, or 404 for a device that is not
registered. `swage device connect` dials again 2 seconds after any closed
connection or failed dial, and stops only at `Rejected` or an interrupt. To
keep a device out, revoke its secret (`POST /api/secrets/{id}/revoke`), then
close the connection. No route deletes a registration.

The gateway records device connections, disconnections, invocations and
settlements under the device's ID on a best-effort basis. A failed audit
write can leave a gap.

## Gateway lifecycle

### Status

`swage gateway status` reports the running gateway's state: PID, discovery
address, uptime, and health. When no runtime metadata file exists and no
running gateway can be recovered at the recovery address, it prints "Gateway
is not running" and exits successfully (exit 0). When the metadata names a PID
that is no longer running, it prints "Gateway is not running (stale runtime
metadata)", leaves the file in place and exits non-zero
(`ClientError::GatewayNotRunning`). The next successful start publishes fresh
metadata. A live process that does not answer its health check is reported as
"Gateway process is running (PID <pid>) but not responding to health checks",
exiting non-zero. The health is `healthy: idle`, `healthy: busy`, `degraded:
shutting down` or `degraded: disconnected device`; the last means that a
device connected since the start is away or stale, not that the gateway is
unwell.

### Start recovery

`swage gateway start` (`cli/start.rs`) first takes the data-root hold
(`DataRootHold::acquire`). Where the hold is `HoldRefused::Taken` and a launch
record names the holder, it fails with `GatewayAlreadyRunning`, naming the
root and that PID. It then looks for a serving gateway
(`recovery::find_running`): runtime metadata counts only where its PID is a
gateway process that owns the listener and published that metadata file;
otherwise it probes the address from `--host` and `--port`, then the root's
`service.json` lifecycle defaults, then `127.0.0.1:3000`. It never reads
`config.toml` for the probe. A serving gateway found either way fails the
start with `GatewayAlreadyRunning`. Stale metadata is ignored, not removed.

A detached start gives the launch 5 seconds to serve or to reach its next
stage, then prints "Gateway did not become ready within 5s.", ends it and
exits non-zero. It reads the gateway's launch record (`launch::LaunchRecord`),
under the first `swage-launches` directory outside the data root. Candidates
in order are `$XDG_RUNTIME_DIR` if set, `/run/user/<uid>` if present and
`~/.local/state` under an absolute home. Failure to resolve or create the
chosen location stops startup. Time spent reading, rebuilding or committing
a store does not count against the wait; `Phase::Failed` ends it with the
launch's reason. Before `Launch::commit`, a failure (configuration, bind)
leaves the store as it was (`Boundary::Before`); after it, the migrated store
stays (`Boundary::After`). A store carried forward prints "The store was
carried forward from the schema introduced in release
<release>." on stderr.

### Data root anchoring

One gateway holds a data root at a time, as an open directory and not a path,
and marks it with a lock on `gateway.lock` beneath the root. It takes the
directory's own lock too where that is free, which keeps out a 0.0.3 gateway.
A start whose path leads to another directory than the one held is refused.

### Restarting

A standalone `swage gateway restart` (`cli/restart.rs`) reserves the next
hold on the running gateway's own data root before stopping it, and refuses
(`GatewayRestartRefused`), leaving the gateway running, where:

- the running gateway's data root and runtime directory cannot be recovered
  from its process;
- that PID is not among `Reserved::holders()` for the reserved directory,
  unless it holds no lock, has runtime metadata and has the store's
  database open (a gateway of 0.0.2 or earlier);
- `startup::check_restart_files` refuses: `check_data_root_store` does not
  recognise the store, or `ProviderCallPlacement::load` cannot read the
  provider call placement;
- the data root path no longer names the reserved directory once those
  checks have run (`Reserved::named_by`): "The data root <path> changed
  during restart checks."

It then stops the gateway, takes the hold as it is released
(`hold_once_released`) and starts on that directory with the old gateway's
explicit bind. Where no gateway is found, restart refuses if the root is in
use and otherwise starts. A restart through a systemd service
(`supervisor::gateway_service`) refuses `--host`, `--port`, `--foreground` and
`--log-file`, then restarts the unit. It refuses a unit whose `ExecStart` is
not a direct gateway start, one that sets `ExecStartPre`, `ExecCondition`,
`ExecStop`, `ExecStopPost`, `RootDirectory`, `RootImage`, `PAMName`,
`RuntimeDirectory`, `BindPaths`, `BindReadOnlyPaths`, `TemporaryFileSystem` or
`MountImages`, and one with `DynamicUser`, `RootEphemeral` or `ProtectHome`
on; it first checks the data root the unit selects for its next start and
leaves the service running where it cannot verify that the gateway holds that
directory, recognise its store or read its provider placement. The service
opens the path again after these checks, so they rely on the path and unit
configuration staying stable until restart completes.

`POST /api/settings/restart` (`settings::restart_gateway`, Settings' **Restart
Swage** and the `settings` tool's `restart_gateway`) restarts the gateway from
within, however it was started. `startup::FreshStart::check` first checks that
the program is there, that the data root's path still leads to the directory
the gateway holds, that the store, the configuration, the managed secret key and
the provider call placement can be read, and that the address to serve on is
one, whether the command line, `service.json` or `config.toml` gives it; a
failure is refused and the gateway runs on. The
gateway then stops as at any stop, and `self_restart.rs` (`StartedAs`)
replaces its process with the program at the same path, under the arguments
and environment it was started with, keeping its PID and passing on its hold.
A `--host` or `--port` given then still applies; one left out is read again from
`service.json` (`swage gateway set-defaults`), so a value saved since applies.
A gateway set to port `0` listens again on the port it had, unless something
else has taken it.
A stop asked for meanwhile is a stop. When an agent called `restart_gateway`,
that turn completes cleanly without a fault during shutdown (other running
turns are interrupted as usual), and once the fresh gateway starts it posts
one confirmation line ("Swage restarted and is running.") to that
conversation's thread from `restart-notice.json` and removes the file.

## Recovery exports

| Request | Body | Result |
|---|---|---|
| `POST /api/recovery/exports` | None | 201 `RecoveryExportSummary`: `id`, `created_at`, `size_bytes` and the counts `topics`, `workspaces`, `sessions`, `secrets`, `channel_links`, `devices`, `schedules` |
| `GET /api/recovery/exports` | None | `{exports: [RecoveryExportSummary, ...]}`, newest first |
| `GET /api/recovery/exports/{id}` | None | The bundle (`GatewayRecoveryBundle`); 404 once it is gone |
| `POST /api/recovery/import` | `{"bundle": <the bundle>}` | 202 with no body |

The gateway keeps the last 20 exports in memory and loses them at a restart.
Settings → Recovery has **Export now**, **Download** and **Refresh**, and no
import. The `recovery_export` tool captures and lists, and cannot read a bundle
or import one.

A bundle holds topics, attached folders (path, permissions, trust), sessions
(agent, metadata, `permission_preset` and `ask_before_changes`, without
messages), secrets, channel links, devices and schedules (with
`limits_handed_on` and `work_behind`, whose sessions the import renames to the
ones it makes). A `managed` secret carries its value in clear; an `env`, `file` or
`command` secret, a login in the person's own password store included, carries
its reference alone. Messages, memory, the knowledge base,
`config.toml` and the audit trail are not in it.

A topic is carried without its own `config.toml` or instructions, and a
session without its model or permission preset. After an import, restart the
gateway: the running providers do not take up the imported keys by themselves.

An import is refused with 422 "gateway recovery import requires a fresh
instance" where the gateway has a topic, a General session, a channel link, a
device or a schedule. An import that fails part-way keeps the rows it had
written. A retry is refused once any of those five is among them: start again
on an empty data root. Secrets keep their ids and references, and a revoked
one stays revoked; one owned by `agent` becomes `operator`'s. Topics, sessions
and schedules get new ids.

## Wire error contract

A gateway `ApiError` returns `{"code":"<snake_case>","message":"…"}`
(`ApiErrorBody` in `swage-protocol::client::error`). Handle non-JSON and
empty error bodies as well. The frontend fallback returns an empty 404 for
an unmatched `/api/` path. Axum's `Query` extractor can return a plain-text
400 for an invalid query such as `GET /api/sessions?archived=maybe`. Response
masking returns an empty 500 if it cannot read the body.

### ErrorCode enum

`ErrorCode` (`swage-protocol::client::error`) names one HTTP status each:

| Code | Status | Meaning |
|---|---|---|
| `malformed_body` | 400 | Body was not valid JSON or could not be read |
| `unauthorised` | 401 | Request reached a gateway bound beyond loopback without its token |
| `forbidden` | 403 | Caller may not perform this operation |
| `not_found` | 404 | Addressed entity does not exist |
| `conflict` | 409 | Collides with existing state |
| `save_unconfirmed` | 409 | Provider wrapper write uncertain. Read `GET /api/settings/provider-wrappers` before retrying. |
| `turn_in_progress` | 409 | Conversation already has a turn in flight |
| `already_connected` | 409 | Conversation already has a live connection |
| `unsupported_media_type` | 415 | Missing `Content-Type: application/json` |
| `validation_error` | 422 | Body parsed but failed validation |
| `sign_in_unsupported` | 422 | Provider offers no sign-in flow of the requested kind |
| `internal_error` | 500 | Unexpected gateway failure |
| `runtime_error` | 500 | Automated execution did not produce its required result |
| `provider_error` | 502 | Upstream model provider failed |
| `provider_unreachable` | 502 | No connection to the provider's server |
| `provider_key_unavailable` | 422 | Swage could not read the configured key on this machine. No request went to the provider |
| `provider_refused_key` | 502 | Upstream model provider refused the key it was sent, or wanted one and was sent none (a model listing answered 401, 400 naming the key as not valid, or 403 to a request without one; OpenRouter's `/key` answered 401; or any 403 that names the key) |
| `sign_in_failed` | 502 | Provider refused or could not complete sign-in |
| `delivery_failed` | 502 | Gateway could not deliver output to its destination |
| `provider_runtime_unavailable` | 503 | Provider runtime could not be started or reached |

The HTTP status is a projection of the code (`ErrorCode::status`), never an
independent fact. Codes serialise as `snake_case` strings via serde.

### Coverage

Every gateway error carries one `ErrorCode`. Body-parsing rejections
(malformed JSON, unsupported media type, an unknown field, which the
message names) come in the same `ApiErrorBody` shape, apart from the
exceptions listed above. The Rust client (`swage-client`) parses the body
into `ClientError::Gateway`.

## API reference

The published client OpenAPI reference is
`crates/swage-protocol/schema/client-openapi.json` in the source
repository; the gateway does not serve it.
It covers a subset of client routes, including `GET /api/secrets`.
See [Provider credentials](#provider-credentials) for registration requests.
JSON Schema contracts for the client, hosting, device and channel surfaces
are in `crates/swage-protocol/schema/` in the source repository.
HTTP failures use the [wire error contract](#wire-error-contract).

### Stream a conversation's events

Get the conversation ID from `GET /api/conversations` or the response to
`POST /api/conversations`. Open a WebSocket at
`ws://<gateway>/api/conversations/<id>/ws` (use `wss://` over TLS). The
socket is a view of the conversation, and the gateway admits one view per
conversation at a time. A second socket has the gateway ask the holding view
for a sign that it is there, with a `heartbeat` sent at once, and waits for
its first frame. Once the holder answers, the second socket receives an
`error` event with code `already_connected`, then closes. It may dial again.
If the holder closes its socket or falls silent instead, the second socket
is admitted at that moment and its first frame is `attached`. Send nothing
you mean the gateway to act on before `attached`. When pairing is
required, send the gateway token in the upgrade's `Authorization: Bearer <token>`
header and on the HTTP request. See [Access gate beyond loopback](#access-gate-beyond-loopback)
for other token carriers. The frames and their order are the contract in
`swage_protocol::client::websocket`.

Name the optional channels in the address's query, where they are in force
from the socket's first frame. This address asks for context, tools and retries.

```text
ws://<gateway>/api/conversations/<id>/ws?channels=context,tools,retry
```

- `context` adds context assembly reports and available usage fields on
  `turn_complete`.
- `tools` adds `skills_loaded` (the turn ID and the names of skills in its
  opening context), `tool_preparing`, `tool_preparation_ended`, `tool_start`,
  `tool_progress` and `tool_end`.
- `tool_arguments` adds partial argument text for tools being prepared.
- `retry` adds provider retry progress.

`view=<uuid>` in the same query names the view the socket belongs to, the
same on each socket that view opens. `GET /api/conversations/<id>` answers
with the name of the view holding the conversation's socket (`view`) and
with the `client_id` of each `send_message` the gateway has read and not yet
recorded, queued or refused (`arriving`). Both are read before the messages
and the queue. Both this route and `GET /api/threads/<id>` read the
thread's messages, turn states and session queue in one snapshot. A branch
uses the queue read with its own messages, so a Stop returning a message to
the queue between requests cannot make it look missing.

A channel name the gateway does not recognise is ignored. A `subscribe` frame
(`{"type":"subscribe","channels":["tools"]}`) adds channels to an open
socket and is acknowledged with `subscribed`, whose `channels` array lists
the recognised names from the request. It carries only what is sent after
that acknowledgement.

The first frame an admitted socket receives is `attached`. It lists the
channels in force (`channels`), says how often the gateway sends
`heartbeat` (`heartbeat_interval_ms`, 5000 unless set otherwise) and how
long to wait in silence before taking the socket for dead and dialling
again (`silence_limit_ms`, 15000 unless set otherwise), and names the turn
that is running, where one is (`running_turn_id`). Answer every `heartbeat`
frame at once with `{"type":"heartbeat"}`. The gateway closes the socket of
a view it has not heard from for one interval less than the silence limit,
which releases the conversation to another view. The answer does not count
as activity in the conversation.

Every turn's frames reach the sockets attached to its conversation, whatever
started it: a person, an HTTP submission, a schedule, a channel, a memory
pass, a workflow or a delegating agent. The frames of a turn nobody watches
are kept only for the replay below, and dropped when the turn ends.

Where a turn is running when the socket attaches, the gateway then sends that
turn from its start: `turn_replay_started`, the turn's frames in the order
they were sent — with each run of `token` or `reasoning` frames coalesced
separately, and oversized tool arguments or results replaced by a short notice
if the turn's retained tool payloads exceed the replay budget (the full values
remain in the record) — then `turn_replay_ended`. Build the replay separately,
replace the running output when the replay ends and read subsequent frames as
live. In a replay, the frames that begin something — `turn_started`,
`queue_drained`, `tool_preparing`, `tool_start`, and `context_compaction` with
`active: true` — carry `began_ms_ago`, how many milliseconds ago it began, so
count a wait from then. The web UI times "Preparing reply" from the start of
the turn, and "Preparing" a tool or "Summarising conversation history" from
the start of that. A second window, whose socket is refused while the first
holds the conversation, counts from when the turn's request was recorded. A
turn's frames open with `turn_started` or `queue_drained` and close with
`turn_complete`, `turn_failed`, `turn_interrupted`, `cancelled`,
`output_schema_failed`, or a turn-ending `error` (such as `approval_timeout`
or a runtime failure; a request-level `error`, such as `request_failed`,
leaves any running turn carrying on). The `token`, `reasoning`,
`context_compaction`, `tool_preparing`, `tool_arguments`,
`tool_preparation_ended`, `tool_start`, `tool_progress` and `tool_end` frames
belong to the turn opened last. A `context_compaction` frame's `active` flag marks
preparation of a shorter history. Draw the `content` of each `reasoning` frame
as a separate passage from the `token` reply text, joining adjacent fragments
of the same kind.

These two frames carry the model's words as it writes them, with registered
secret values masked: text that may open one is held back until it is settled.
The recorded reply, which is the one to keep, follows the turn's closing frame
in a `message_appended` frame whose `message` has the turn's `turn_id`; draw
it in place of the text drawn live. An `output_schema_retry` frame says the
reply did not meet the turn's output schema and the model is answering again:
drop the reply text drawn so far, and keep the reasoning and calls.

Each `tool_preparing` frame names a proposed tool and gives its `index` within
the provider attempt. To show arguments in an open preview, subscribe to
`tool_arguments`. The gateway sends the text so far for each active index with
`replace: true`. Replace the preview with that frame’s `content` and append
subsequent fragments with `replace: false`. Unsubscribe when the preview
closes, with `{"type":"unsubscribe","channels":["tool_arguments"]}`, which is
not acknowledged. The text may be incomplete or truncated. When `tool_preparation_ended` carries
an `index`, retire only the preview with that index so other calls still being
prepared remain visible; when `index` is absent or the turn ends, clear all
previews. A provider can abandon a
call before execution. Only `tool_start` means the call is running and
supplies its complete arguments. A `tool_progress` frame gives a running
call's latest `message` on what it has done so far, in place of any before it.
A matching `tool_end` settles the call.

A message is sent as `{"type":"send_message","content":"…"}`, with optional
`client_id`, `retry_of`, `attachments`, `thread_id` and `selected_model_id`.
Its text activates skills by the same slash-name rule as `swage run` ([Follow
one submission](#follow-one-submission)). The skills activate in the turn that
carries the message, once its admission has let the message through, each
answered with `skill_activated` or `skill_already_active` on that turn's
stream: a message that waits in the queue activates nothing until its turn,
and one refused at admission activates nothing. `activate_skill` and
`deactivate_skill` frames (`name`) change a session's active skills without
sending a message. `activate_skill` answers as above, or with an `error` of
code `skill_not_found` for a name the session cannot use; `deactivate_skill`
answers `skill_deactivated`, or an `error` of code `request_failed`, which is
what an agent-level skill always gets.

While a turn runs, `steering_available` identifies a `turn_id` and
`thread_id` that can take further input. It is replayed on reconnect.
A `send_message` with `steer_turn_id` set to that turn can reach its
next request on the same thread. A message with `queue_only: true`
waits until the turn ends. Neither can answer a question. Retries,
changes of model and slash commands require a new turn.
Clients that omit both fields keep the existing send behaviour unless
`interrupt_turn_id` names the turn to stop before sending this message
first, in which case a missed stop returns `message_refused`.

The browser starts with `busy_send` set to `steer`. The setting also
accepts `queue`. A message waits durably in either case. The
`message_queued.queued.id` matches `queued_message_sent.queued_id`.
If the recorded message's `turn_id` matches the target, the correction
went to that turn. Where `steering_sent_to` names a program, delivery to
its model is unconfirmed. A different turn ID means it ran as queued input. A queued acknowledgement alone confirms no delivery.

To retry a failed turn on the same thread, send a `send_message` frame
with `retry_of` set to that turn's ID. Supply the original submitted text
and attachments in order. Join the texts of a queued batch with two
newlines. The gateway checks the thread, failed state and submission
before linking attempts. A mismatch or an absent ID makes an ordinary
send, even when the text repeats. A queued retry runs in its own turn.

A `send_message` refused before it has a turn — for example because the
conversation's model is switched off — neither starts a turn nor joins the
queue, and nothing of it is recorded. The gateway answers that socket with
`message_refused` (`client_id` as the frame carried it, `code`
`request_failed`, or `internal_error` where the session's skills could not be
read, `message` saying why); a running turn carries on. Give the message's
text and attachments back to the composer. The same frame follows for a
message a plugin vetoed as its turn began, whether it had been queued or
began that turn itself, so keep a message's text and attachments until its
turn answers. A send that has its turn and then fails ends that turn's frames
with `turn_failed` or a turn-ending `error`, on the turn's own stream.

A frame that does not parse as a client frame, one missing a required
field included, is answered with `error` (`code` `request_failed`,
`message` beginning `invalid event:` and naming the fault) and changes
nothing.

An `approval_required` frame (`approval_id`, `subject`, `offered`, `prompt`,
`timeout_at` where the question has a timer) asks the person a question.
Answer it with `approval_decision` (`approval_id`, `decision` `approved` or
`rejected`, `scope` one of `offered`, `once` when omitted, optional
`reason`). Show any `alternatives` with the original subject. For a remembered
approval only, send `alternative` as the zero-based index the person chose.
Omit it for the original request, a one-off answer or a refusal. The same
fields apply to HTTP approval summaries and decisions.

For a reviewed plugin install, `subject.kind` is `tool_version`. Preserve
`tool`, `arguments_hash` and `digest` together. The last two identify the
arguments and the inspected package and effects. Administrator commands
use `item.kind: "administrator_command"` within a `resource` or one of
the `needs` of `schedule_needs`. Show the destination and login even for
an alternative covering all commands.

The gateway answers with one of these frames.

| Frame | When |
|---|---|
| `approval_confirmed` (`approval_id`, `decision`, `reason`) | The answer is recorded |
| `approval_decision_error` `invalid_decision` | `decision` is neither `approved` nor `rejected` |
| `approval_decision_error` `not_found` | No question has that `approval_id` |
| `approval_decision_error` `already_decided` (`current_state`) | The question was already settled |
| `error` `request_failed` | The answer could not be recorded, or the frame did not parse: a frame missing `approval_id` or `decision`, or with an `approval_id` that is not a UUID, names no question, and the question stays open |
| `approval_expired` (`approval_id`, `timeout_policy` `reject` or `interrupt`) | Nobody answered before `timeout_at`; where that ends the turn under `interrupt`, `error` `approval_timeout` follows, or `turn_interrupted` with code `approval_timeout` where the question was one to run a call unsandboxed |

Wait for `attached` before submitting over HTTP.

Keep reading the socket and send `POST /api/turns` with `Content-Type:
application/json` and a body such as
`{"conversation_id":"<id>","message":"Summarise this conversation."}`. The
HTTP response is `202 Accepted`. Its `turn_id` identifies the submitted turn,
including when `status` is `queued`, and polling it always says what became of
the request. Polling returns `state: "queued"` while the request waits behind
a running turn or earlier messages. Requests waiting for a new turn reach
turns in the order they were accepted, except that an interrupting message
runs first in a turn of its own. Unless stopped by such a message, a turn
that ends `cancelled` or `interrupted` leaves requests behind it `queued` until
another message is sent to the conversation or the gateway restarts. When the queue
drains, an API submission starts its own unattended turn with the same ID and
the options supplied in the request. The `queue_drained` event names that
turn, and `queued_message_sent` maps the original queued message ID to the
recorded message ID. A request that turn refuses ends it `failed`, with
`failure_message` saying why:

- Refused at admission, or blocked by an inbound hook from the gateway's
  hook registry (`InboundRefusal::Refused`, which also covers attachments the
  turn's provider does not accept): the message is
  kept on the failed turn with its attachments, out of the model's history,
  and `request_recorded` carries it; read it from
  the thread `queue_drained.thread_id` names: `GET /api/threads/{id}`
  (`ConversationThreadDetail`). `GET /api/conversations/<id>`
  (`ConversationDetail.messages`) reads the root thread alone, so it does
  not hold a request refused on a branch.
- Vetoed by a plugin hook the turn's revision attaches at `message_inbound`
  (`InboundRefusal::Vetoed`): the message is deleted
  (`messages_removed` names its `id`), and a platform-origin message saying
  the request was refused and not kept stands for it on the failed turn. That
  message's `refused_because` (`MessageView`) is the hook's own reason, apart
  from the diagnostic in `failure_message`. For each one sent with a
  `client_id`, `message_refused` follows on the conversation's socket.

A request removed before it ran, because its conversation or topic was
deleted, polls as `state: "discarded"` with `failure_message` saying how. A
turn that was running then polls as `cancelled`, with `failure_message` "The
reply was stopped to delete the conversation." (or "… the topic."), and is
still answered once the conversation is gone.

Each event is a JSON text frame with a `type` field. An immediate HTTP
submission emits `turn_started` with the turn and thread IDs before the
first output. The socket delivers `token` frames as the reply streams
and `turn_complete` when the reply is recorded. With or without optional
channels, completion includes the turn ID and carries `incomplete_reason`
or validated `structured_output` when available. Handle failure and
cancellation events as well. For recorded state and results, poll
`GET /api/turns/<turn_id>`. The socket delivers live events and may miss
events sent while it is disconnected. A Stop that cuts off inbound
admission of a turn the queue drained puts the untouched inputs back at the
front of the queue under their queue IDs and sends `queue_restored`
(`session_id`, `inputs`). A request that started its turn directly, without
waiting in the queue, is not put back: its turn ends `cancelled` and its
message is not recorded.

`GET /api/turns/<turn_id>` (`TurnPollResponse`) gives `serving_models` once
the turn has ended: the distinct `{model_id, provider, provider_id?}`
pairs that supplied its reply or part of it, in order of first
contribution, read from the turn's snapshot (`handlers::turns`): each
provider attempt that succeeded or contributed output, then the models a
runtime that owns its own calls (Codex, Antigravity, Claude Code) reported. `[]` means the record
holds no such evidence; the field is absent while the turn runs, on a
`queued` or `discarded` submission, which never became a turn, and where
the snapshot could not be read.

### Follow one submission

Each client can follow its own submission on a WebSocket while a browser
views the same conversation. The client contract defines
`TurnFollowRequest` and `TurnFollowEvent`.

1. Open `ws://<gateway>/api/turns/follow` (`wss://` over TLS), using the
   gateway's usual WebSocket admission.
2. Read `ready` and keep its `turn_id`. Send one JSON text frame with
   `type: "submit"` and a `request` in the shape of `SubmitTurnRequest`.
   The submission uses the same unattended policy as `POST /api/turns`.
   A text frame that does not parse as a submission, or a binary frame,
   is answered with `not_accepted` and the stream closes.
3. Read `accepted` with the thread and submission state, or `not_accepted`
   with the API error. After acceptance, `started` marks execution and
   `requeued` reports a queued submission's return to the queue when a
   Stop cuts off its admission; a submission that started its turn
   directly is not requeued, and that Stop ends it `cancelled`. A submission
   discarded before execution receives no `started` frame; it ends with
   `ended` whose outcome has `state: "discarded"`.
4. Read `token` frames, any `incomplete` reason, and
   `approval_required` (`approval`: the `ApprovalSummary` that
   `GET /api/approvals` lists) and `approval_settled` (`approval_id`,
   `decision`, absent where nobody answered) for questions this turn
   raised. The stream answers no question. The stream ends with `ended`
   and its settled `TurnPollResponse`, or `record_lost` and an audit
   error; a question still open at that point is first settled with no
   decision.

   Registered secrets are masked in these tokens, as in a conversation
   socket's. While any secret is registered, a JSON document in the reply is
   sent once it is complete, since only the whole document shows a value spelt
   another way. Where the turn has an output schema, the recorded reply
   arrives as one `token` before `ended`, because printed text cannot be taken
   back.

After `submit`, send nothing but WebSocket ping and pong frames: any other
frame from the client closes the stream. The stream also closes without a
terminal frame when the gateway shuts down or when the client falls 256
notices behind.

If the stream drops after `ready` and before its terminal frame, poll
`GET /api/turns/{turn_id}` using the ID from `ready`. A 404 there means
the gateway holds no submission under that ID: none was sent, or it was
not accepted. A stream that drops before `ready` has submitted nothing and
has no ID to poll. Closing the stream leaves any accepted submission queued
or running.

`swage run` uses this stream. Each whitespace-separated word of the prompt
that is `/<name>` outside Markdown code, where `<name>` is an effective skill
of the session, activates that skill once, in the turn that admits the prompt.
The word may open with `(` or `[` and end with any run of `.`, `,`, `!`, `?`,
`:`, `;`, `)` and `]`; any other character before or after the name, such as a
quotation mark (straight or curly) or `…`, leaves the word naming no skill,
and so does a word holding a backtick (`skill/slash_names.rs`). Code is what a
CommonMark reader with tables switched on finds as code: an inline code span,
or a fenced or indented code block, a block quote's, list item's or table
cell's included. The prompt reaches the model exactly as given, its commands,
indentation and surrounding whitespace included. A plain `POST /api/turns`
from a client activates no skills; an agent's `submit_turn` does. On an
incomplete reply, the command keeps the partial reply on stdout and reports
the failure on stderr. Where the turn raises a question still open, the
command exits non-zero with the question and the conversation's address to
answer it in. Every ending but `completed` exits non-zero; a `completed` turn
with `--audio-output` exits non-zero where the speech cannot be synthesised or
written.

## Build commands

Run these from the root of a source checkout; each needs `just`.

| Command | Does |
|---|---|
| `just fetch-v8` | Downloads the V8 static library pinned in `v8-archive.toml` and checks its checksum; the build recipes run it first |
| `just build-dev-embedded` | Builds the gateway with the current frontend embedded |
| `just install [prefix]` | Builds a release gateway with the frontend embedded, replaces `<prefix>/swage` (default `~/.local/bin`) and runs `gateway restart` where a gateway is running and healthy |
| `just install-lan [prefix] [host] [port]` | The same, and saves the binding with `swage gateway set-defaults` in the data root's `service.json`; an omitted host or port keeps the saved value, else takes `0.0.0.0` and `3000` |

`V8_FROM_SOURCE=1 cargo build --locked --bin swage` compiles V8 from source
instead of the pinned archive, which exists for `x86_64-unknown-linux-gnu`
alone.

## Client-side route preservation

Conversation links use `/conversations/{id}` and
`/conversations/{id}/surfaces/{surface_id}`. Browser back/forward navigation
to a conversation behaves as follows:

- **Already active:** the web UI fetches `GET /api/conversations/{id}` to
  confirm the conversation still exists, keeping the loaded state. On 404 or
  422 it clears the conversation and falls back to root, saying "The session
  you had open was deleted."; on any other failure it keeps the conversation.
  An address that names another branch (`?branch=<thread id>`, or `main`) or a
  message (`#message-<n>`) loads that instead.
- **Different conversation:** the conversation is loaded in full. A stale link
  that returns 404 falls back to root with "That session no longer exists. It
  may have been deleted." A 404 from in-page selection while a conversation is
  open, or another load error, shows the error and restores the open
  conversation's URL, or root if none is open.

The not-found notice appears for back/forward navigation and for an initial
surface link alike. When a scope was in view, it keeps a pending start (the
composer stays open; the next message creates a session there); otherwise
a new session is made ready at the root.

A session requested before a scope change remains in the requested scope;
it does not become active in the newly selected scope.

## Tool-call recording and replay

Tool calls are recorded in two phases. A record is created when the model
selects the tool call (`create_tool_call`), before execution begins. Once
execution completes, the record is settled with the result
(`update_tool_call_result`). This means a tool call that was selected but
never finished — interrupted by cancellation, a crash, or a turn that ended
before the result could be recorded — has a record with no result.

At turn startup, unsettled tool calls from a prior interrupted turn are
replayed into the conversation history so the model sees what happened.
Completed tool calls replay with their recorded results. A tool call that
was interrupted or whose result could not be recorded replays with an
explicit unknown-outcome text rather than replaying as though it returned
successfully:

- An interrupted call (no result, no status): `"tool call did not report a
  result; its outcome is unknown"` with status `"interrupted"`.
- A call stopped with its turn: status `"cancelled"`. A shell command it was
  running is ended.
- A call that ran but whose result could not be recorded: `"tool call ran,
  but its result could not be recorded"` with status `"result_unavailable"`.

Long completed results replay as a preview with `bytes`, `sha384` and an
optional `full_result_ref`. The SHA-384 digest is of the whole model-facing
result, and a stored result replaces the preview only where its digest is
that one. When the reference is present and the current
turn offers `reference_read` with the `tool_result_read` grant, the replay note gives the retrieval call.
Pass the exact `full_result_ref` as its `reference` argument. Otherwise the
note says the preview is the extent available in the turn. The replay note
depends on the reading turn's tool set and is generated when history is
assembled. The result of a `skill_activate` call replays whole for as long as
the conversation keeps the [opening](agents-and-permissions.md#what-a-conversation-opens-with)
it had when the call was made.

When a tool-call result cannot be recorded (the settlement write fails),
the gateway reports the record loss and attempts to mark the turn
`Failed`. A turn already in `Cancelled` keeps that state.

## Turn completion states

`TurnState` (`swage-protocol::client::conversation`) names the states a turn
passes through. On the wire they are snake_case, as `awaiting_approval`:

| State | Meaning |
|---|---|
| `Pending` | Opened, with the model not yet called. A request waiting behind another has no turn and polls as `queued` |
| `Processing` | In flight |
| `Completed` | Finished successfully |
| `Refused` | The provider refused the request |
| `Incomplete` | The reply was cut short by the output token limit or a provider content filter |
| `Failed` | An error ended the turn |
| `Interrupted` | Ended by a gateway restart or shutdown, or by a question timer under the `interrupt` policy. The turn that asked for the restart (`restart_gateway`) ends `completed` instead, and the gateway adds "Swage restarted and is running." to its conversation once it is back |
| `Cancelled` | Stopped by the user, by an agent in another conversation, or by a change to the conversation's permissions; `failure_message` says which |
| `AwaitingApproval` | A question to the person is open. This is shown also while the turn waits for a child |
| `Delegating` | Waiting for the answer of one or more children (`completion_mode: "wait"`). A detached child leaves its parent as it is |

An incomplete turn is surfaced through two paths. The `turn_complete`
WebSocket event carries an `incomplete_reason` string naming the cause
(e.g. the output token limit), delivered live to connected clients. For
persistence, the agent appends a separate platform-origin message whose
content states the cause; this message carries `TurnState::Incomplete` and
is what the conversation shows after a reload. `MessageView` has no
`incomplete_reason` field — the cause is in the platform message's content.
The partial text the model produced is retained on the assistant message.

The agent loop ends a turn as `Failed` (`AgentError::RepeatedToolFailure`)
once one call, the same tool with the same arguments, has failed
`tools.max_identical_failures` times (default 3, from 1 to 100) since the
last successful tool call or the start of the turn. A call
refused without running (`ToolOutcome::Refused`) counts in every turn; a
call that ran and failed counts only where approval prompts are off, an
unattended turn. The failure message names the tool, how many times, and
the last call's result; it says the call never ran only when every one of
those failures was a refusal.

A failed, interrupted or cancelled turn keeps its explanation text and its
tool calls in the conversation after a reload. A `MessageView` carries its
reply text, readable reasoning and tool calls as `parts` in arrival order.
Only `{"type":"text","text":…}` parts contribute to `content`.
`{"type":"skills_loaded","names":[…]}`, `{"type":"reasoning","text":…}`
and `{"type":"tool_call","call":…}` parts sit alongside them. Where only the provider replay record gives
the reasoning, its readable text precedes that round's answer. Text the gateway kept from views while it
ran (hooks or an output schema may rewrite a reply until its turn ends)
comes where views were sent it, after the calls made before then. A reply
whose order was not recorded carries its calls and then its whole text as
one part. Calls appear on assistant
messages, including a partial reply. If the turn has no assistant message,
the last message carries the calls after its text. The last message
carries `failure_message` when present, including the reason a required
step failed. For a key or connection failure or a call stopped by a
wrapper, the live `turn_failed` event and that message also carry
`provider_failure`. Its `cause`, `model` and optional `provider_id` give
the heading and link to provider settings independently of the full
diagnostic. `step_failure_notices` carries reasons
that were shown while taking the site's normal fallback. The last
assistant reply carries them, or the last turn message if there is no
assistant reply. The web UI renders both fields as text and offers
**Try again** on a failed turn, until a later turn for the same request has
been answered or has failed in its turn. Once a retry reaches model history, it
replaces earlier unanswered attempts at the same request there. All
attempts stay in the transcript. An attempt with a partial reply or a tool
round keeps its input in model history too.

Failed shell commands and workflow runs show as failed on their tool rows,
both during the turn and after reload.

## Turn graph

In the context report, `TurnGraphAccount` records filler and fallback detail
for `context_program` and `succession`. The `hooks.attached` and
`hooks.skipped` lists describe resolution at turn setup. An attached hook
can have no matching event to handle during that turn.

The active revision specifies the fillers for fixed kernel slots. `steps`
must list slots in `TurnSlot::ALL` order (`context_program`, `succession`,
`model_call`, `tool_dispatch`, `curator`, `judge`), each slot's `before`
steps, body, then `after` steps; otherwise validation fails with "live
steps must follow the kernel's order: …". The `succession` slot can use a
saved workflow from the general scope. Hook attachments have their own order.

Send `{"graph":{"steps":[...],"hooks":[...],"branches":[...]}}`.
`steps` is required. `hooks` and `branches` default to empty arrays.
A step is `{id, slot, filler}`. Fillers use `{"kind":"builtin"}`,
`{"kind":"plugin","name":"…"}` or `{"kind":"workflow","name":"…"}`.

- The live path requires `context_program`, `model_call`, `tool_dispatch`
  and `judge` once each. It may include `succession` and `curator` once. A graph without
  `curator` runs no idle curation pass, as `memory.curator = false` does;
  a sweep already under way starts no further pass. All slots take built-in
  fillers. Only `context_program`, `succession`, `curator` and `judge` take plugins. Only
  `succession` takes a saved general-scope workflow. A plugin must serve
  the named slot. The built-in `judge` applies the person's rules. An isolate
  plugin serving it receives `JudgeRequest` and returns `JudgeReply`, both
  in `plugin-isolate.json`. Return exactly `decision` (`allow` or `refuse`),
  `confident` (boolean) and a non-blank `reason`. A handler that reads a
  stored secret cannot decide. See [Requests beyond the grants](agents-and-permissions.md#requests-beyond-the-grants).
- A step may carry `position: "before"` or `"after"` around a slot's body,
  filled by a plugin (registering the step's ID with
  `swage.provide.slot`) or a saved workflow. Every slot but `judge` takes
  added steps:
  - `succession`, before and after.
  - `tool_dispatch`, before: receives `ToolCall` `{call_id, name, arguments}`
    and returns the call to make. The session's permission and approval
    checks apply to the returned call. A failed step refuses the call.
  - `tool_dispatch`, after: receives `ToolResult`
    `{call_id, content, is_error}` for a tool that returned output
    (`is_error` when its outcome was not success) and returns the
    content the model reads. A call refused before execution, a tool whose
    execution returned an error, and a `delegate` call skip it
    (`ToolDispatcher::after_run` in `swage-tool/src/dispatch.rs`). `call_id` and `is_error` must not change. A
    failed step leaves the result unchanged.
  - `context_program`, before: receives `ContextProgramInput` and returns
    the elements the program composes. It may drop, reorder,
    re-prioritise, edit (in `rendered_messages`) and add elements; an added
    element needs `name`, `priority` and `rendered_messages`. `variables`,
    `assembly_name` and `budget` must not change, names must be unique,
    and tool rounds must be whole. A dropped element is a declared
    omission in the report. It runs on every assembly. A failed or refused
    step leaves the elements unchanged.
  - `context_program`, after: receives `{messages}` and returns the
    messages the model call is sent. A failed step leaves them unchanged.
  - `model_call`, before: receives each round's `ModelRequest`
    `{messages}` and returns the messages the round sends. Each message
    returns in the shape given or as `{role, content}` text, never a tool
    result as text. At least one message is required, and every tool round
    must be whole. Later rounds build on the returned messages; the stored
    record is unchanged. An assistant message may carry
    `supplied_reasoning` (`ProviderMessage` field, or on `{role, content}`
    text); `swage_core::step_message` refuses it on another role or beside
    non-empty `reasoning`, and treats blank as none. Where the model does
    not accept it the adapter omits it and the messages keep it; see
    [Supplied reasoning](#supplied-reasoning) for the record. A user
    message may carry `delivered` (`ProviderMessage` field, or on
    `{role, content}` text): it is material delivered to the agent, not
    someone's message to it, so `ChatMessage::is_from_person` is false
    for it. `step_message` takes the mark as the step gives it and
    refuses it on another role; `ProviderConfig::messages_for_model`
    drops it before any adapter builds its body. A returned request is
    read message by message (`accept_request_value`), so a refusal names
    its position, then as `ModelRequest` for the envelope.
    `step_message_value` names a tool result without its `id`, a
    `supplied_reasoning` that is not a string, and text that keeps
    `reasoning` beside `supplied_reasoning`. It runs every round, after the `context_program`
    after steps. On an installed program's turn it runs once per
    turn, over the context the program is handed. A failed or refused step leaves the messages unchanged.
  - `model_call`, after: receives each round's `ModelReply` `{text,
    tool_calls, finish_reason}` and returns the reply the turn keeps and the
    calls that run, under the session's grants and approvals. Call IDs must
    be non-empty and unique, and `finish_reason` must not change. The round's
    text is held until the steps return. On an installed program's turn, on a
    round the provider cut short and on one that only shapes an answer to an
    output schema, the reply carries no calls in or out. A failed
    or refused step leaves the reply unchanged.
  - `curator`, before: receives `CuratorInput` `{brief}` and returns the
    brief. A failed step fails the pass.
  - `curator`, after: receives `CuratorOutput`
    `{curator_session_id, turn_id, reply, entries_written}`, and only
    `reply` may change.
  - `curator`, body: revision 0 names the shipped `memory-curator`. A plugin
    body receives `CuratorInput` and returns `CuratorOutput`; under the
    `run_turn` grant it calls `swage.runTurn({message, instructions?})` once,
    which runs the pass's turn in the curator session as the curator
    definition (its tools and model fixed; `instructions` replace the
    definition's for that turn, and only without them is the
    `prompts.memory_curator` draw recorded) and answers `PluginTurnReply`
    `{session_id, turn_id, reply, tool_calls[{name, arguments, succeeded}]}`
    (from `list_tool_calls_by_turn`: the stored arguments, masked against
    registered secret values at `create_tool_call`). The answer's session,
    turn and pages must match the turn's record. A `memory_write` that failed,
    with no later successful write to that entry in the turn, fails the pass.
    A second call, or a turn whose path runs a hook or step of the same
    plugin, is refused; the turn is marked awaited by the plugin
    (`PluginInvocations::awaiting_turn`), so its own adapter refuses the
    turn's rounds. A plugin switched off where the pass runs stops the pass
    (above). One on but not serving, or ending before the turn starts, gives
    way to the built-in; after the turn starts, its failure fails the pass.
    `memory_curated` records `curator` `{filler, served, fallback}`. Where the
    revision has a live curator step, the body's visit is a `turn_graph_step`
    (`record_body_visit`): `implementation` is what served, `fallback` why the
    filler did not, `input` the `CuratorInput`, and `result` the
    `CuratorOutput` or `failure` the reason, a throw or a contradicted answer
    included. A revision with no live curator step (`curator` omitted, where
    only an instruction pass runs) records no `turn_graph_step` for the body;
    its `memory_curated` event is the pass's only record of what served.

  `StepFailurePlan` binds the caller's choices to a captured graph
  revision. It accepts the IDs of live added steps and rejects body and
  unknown IDs. `TurnInput.step_failure_plan` carries it independently of
  plugin invocation context. The fresh-reply and curator instruction
  entry points accept those choices as `on_step_failure` with values
  `report` (notice and ordinary fallback) or `stop` (notice and
  `Failed`). A plan applies only to the reply it starts and only to
  visited steps. The curator's before and after steps run on its own
  pass. When an after step stops the pass, the record keeps the answer
  that led to it and any memory writes.

  Each visit is recorded as a `turn_graph_step` audit event with the revision,
  `site`, step (with `placed_by` for a plugin's placement), implementation,
  outcome, input and result. For failures the event records `failure_action`,
  `reported`, `stopped` and `notice`; `reported` is true once the turn's
  storage accepted the write under either action. The shared step recorder
  uses `StepFailure::told` for public reasons, masks registered secret values,
  and supplies a generic reason for a host failure. Under `report` the turn
  appends the reason to `step_failure_notices`; under `stop` it writes the
  reason to `failure_message` instead, unless the turn already carries one,
  which stands; the visit's `notice` then holds the step's reason while the
  turn keeps the earlier one. A plugin step reads a secret its serving
  revision is granted through `swage.readSecret`, as a slot body does, with
  each delivery recorded. An ungranted secret is refused. After reading a
  secret, a step before `tool_dispatch` must return the call unchanged, and a
  step after `model_call` must keep the reply's `tool_calls`. Workers of a
  workflow run that a session starts, and of the workflows it composes, run
  under that session's permission preset. Stopping the turn cancels a step's
  workflow run, and so does the 120 seconds a workflow has to complete, past
  which the step has failed. That run records the step (`graph_step`), and its
  workers' turns, and those of the workflows it composes, serve the active
  graph without that step (`served_graph` in `turn.rs`). An agent a worker
  delegates to serves the whole graph, the step included, as do the workers of
  a workflow filling `succession`, which records no step.
- A hook is `{point, plugin, mode, function?}`. Points are `message_inbound`,
  `tool_call`, `turn_start` and `turn_end`. Use an installed, serving plugin's
  declared hook at that point, at most once per plugin and point among
  attachments without `function`. Modes are `observe`, `rewrite` and `veto` in
  ascending order. The requested mode must be at or below the declared mode.
  At `turn_start` and `turn_end` only `observe` is accepted, whatever the
  manifest declares (`turn_graph.rs` refuses the graph otherwise). `function`
  (`[a-z][a-z0-9_]*`, unique at the point) makes the position a shared
  function: candidates are the serving packages whose `variant_of` lists
  `hooks.<point>.<function>` and whose declared mode the attachment's `mode`
  accepts; the session's recorded draw at that location picks one, `plugin` is
  the default with experimentation off, and a position with no eligible choice
  is skipped (`hooks.skipped`). A `tool_call` hook sees the model's calls and
  the nested calls of the `python_execute` programs the turn runs, a delegated
  child's included; a question about a rewritten call shows it as the hook
  left it, and the approved call reruns as left, past the hook. A plugin's
  `swage.callTool` calls, and Python run through them, are not hooked. The
  settled `tool_call` audit event carries `admitted_as` (tool and arguments)
  when the call ran as something other than what was raised; its summary reads
  `tool <raised> ran as <admitted>
  <status>` when the tool differs. `PluginCallHook` hands each hook the
  call with registered secrets masked (`StepSecrets`); a rewrite that keeps
  the tool has what it left unchanged restored, and one that names another
  tool goes on with every registered value in its arguments masked, kept or
  written (`StepSecrets::restore_calls`, which every added step's return also
  passes through: a `tool_dispatch` before step's call, and a `model_call`
  after step's `tool_calls` not matching a given call by `call_id` and
  `name`). Chains are held to the model's own choice: `ModelCallSite::after`
  masks every call its steps left off the model's tool and notes it in the
  turn's `ModelChoices`, and `call_hook_for` wraps the hooks and dispatch
  steps in `ModelChoiceGuard`, which masks a call that ends on another tool
  than `ModelChoices::chosen` gives. Through `audit_call_hook_recorder`, a
  rewrite is `tool_call_rewritten` (`from` and `to`, each `{name, arguments}`
  masked) and a veto is `tool_call_refused` (`name`, `reason`). Both record
  `call_id`, `turn_id`, `tool_call_record_id` and `location` under the hook's
  plugin. The model is told the reason alone. `PluginRuntime::invoke_hook` answers a
  `HookInvocation` whose `handler_ran` is set as the isolate enters the
  handler, after any reload. `PluginSlot::hook` records each hook's outcome,
  except that a directly attached hook whose plugin was switched off for the
  topic during the turn is passed over with no record: `plugin_hook_failed`
  (entity the plugin; `point`, `location`, `revision`, `turn_id`, `reason`)
  when the handler cannot be reached, throws, is terminated or is stopped, and
  `plugin_hook_answer_unused` (`problem`) for an unusable answer. The Stop
  reasons of `plugin_hook_failed`: "the turn was stopped before the handler
  started" (a directly attached hook, the stop token already cancelled or
  `PluginError::CancelledBeforeStart`); "the turn was stopped while the
  handler ran: {error}"; and "the turn was stopped as the handler answered, so
  its answer was not applied" (an `Ok` answer discarded, its rewrite or veto
  unused). A hook future dropped before its outcome (`UnsettledHook`, as when
  a `tool_call` hook's dispatch is dropped on cancellation) records
  `plugin_hook_failed` with "the call it served was stopped before the hook
  came to an outcome". At a `function` position, `plugin_hook_admitted` only
  once the handler has run, otherwise `plugin_hook_skipped` with `reason` (no
  serving package, "the session's variant could not be chosen: {error}" when
  `select_hook` fails, plugin switched off, host not begun, a failed reload,
  or "the turn was stopped" before the isolate took the call; on Stop the
  invocation is interrupted and still awaited). Every outcome but a used
  answer continues the event. `turn_end` hooks are resolved without the turn's
  stop token; `coordinate_turn` holds them in `TurnEnd` for its caller
  (`process_turn_with_composition_and_focus`), which tells them of a turn that
  returned early with the state it was settled in, and the refused turns of a
  queued batch are told as they are settled. A turn that ended before
  resolving its hooks is told through `turn::tell_turn_end`, which resolves
  them for it; the same call tells a turn whose end its pass held
  (`TurnInput::with_turn_end_held`), which `run_curator_turn` does once the
  steps around the curator have settled the pass. A refused batch turn is told
  through `tell_turn_end` too, so its hooks' records name that turn. A
  delegated child resolves its `turn_end` hooks first in
  `GatewayDelegatedContextAssembler`, without its stop token; an assembly
  failure carries them back in `DelegatedAssemblyError::observe_end` (falling
  back to `tell_turn_end` where they were not yet resolved), and
  `execute_delegation` calls it once it has settled the child, as it does
  after the agent runs. A child dropped with its parent is told by
  `RegisteredChild`'s cleanup. Not told: a turn whose conversation or topic is
  being deleted; a hook whose plugin was switched off for the topic during the
  turn; a child whose `append_message` of its delegated history fails before
  `assemble` (`execute_delegation` returns with `observe_end` still `None`
  after `fail_turn`); and, at shutdown (`shutdown_active_turns`: turns
  interrupted, then `plugin_invocations.stop()`), an end hook admitted after
  the stop is refused by `begin_with_stop` with "the gateway is shutting down"
  and recorded `plugin_hook_failed`, its handler not run.
- A branch is `{id, from, steps}`. `from` is the live succession step's ID. A
  branch has exactly one step, also in `succession`. Branch IDs must be
  unique, and step IDs must be unique across live and branch steps. A
  succession body with before or after steps cannot be shadowed. A branch is
  drawn at the experiment location `turn_graph.<branch id>`; its result is
  only the `turn_graph_shadow` audit event (`turn_id`, `step`, `live_summary`,
  `shadow_summary`, `shadow_failure`).
- A plugin places itself through its manifest's `[graph]` table
  (`swage_plugin::manifest::GraphDeclaration`): `[[graph.steps]]`
  `{id, slot, position}`, `position` `before` or `after` and `id` one of its
  `provides.slots`; `[[graph.hooks]]` `{point, mode}`, at a point it
  provides a hook whose declared mode allows `mode`. Never a body. The
  revision stays the owner's; `TurnGraphService::served(topic_id)` (in
  `turn_graph/placement.rs`) is what a turn runs: the active revision with
  every serving plugin's placements composed in, less those whose plugin
  revision does not serve in that topic. The composition is remade when the
  active revision or `PluginService::generation()` moves. Plugins compose in
  name order, placements in manifest order; a placed step follows the
  revision's own steps on its side, a placed hook the hooks at its point.
  A live revision step with the declared ID and that plugin as filler, or a
  revision hook attaching that plugin at the point, takes the placement
  over (`taken_by_revision`); a step ID the revision uses otherwise,
  including in a shadow branch, refuses it; `declined_placements` (plugin names) declines a plugin's placements.
  Each placement is validated as the graph with it added, holding only
  placed steps and hooks to what is installed; a failure refuses that one
  placement with the reason. Placed elements carry `placed_by`
  `{plugin, revision}`; a proposed revision carrying `placed_by` is
  refused. Each change is one `turn_graph_placements_changed` audit event
  (`placements`, `changed`, `withdrawn`), seeded from the last one at
  load so a restart that changes nothing records nothing.

See the client schema, `crates/swage-protocol/schema/client.json` in the
source repository (`$defs.ProposeTurnGraphRequest`).

| Request | Response and behaviour |
|---|---|
| `GET /api/turn-graph` | `TurnGraphResponse` with the active revision number, all recorded revisions, `placements` (each `DeclaredPlacement`: `source`, `placement`, `outcome`, `since`) and `composed`, the active revision with the placements added. |
| `POST /api/turn-graph/revisions` | Send `ProposeTurnGraphRequest` (`{graph, replaces}`). `replaces` is the active revision the graph was made from; 409 and no record where another is active by now. The gateway validates and records the candidate. A valid candidate becomes active. An invalid candidate returns a `TurnGraphRevision` with `activation: "failed"` and `failure`. |
| `GET /api/turn-graph/revisions/{revision}` | Read one `TurnGraphRevision`. |
| `POST /api/turn-graph/revisions/{revision}/activate` | Send `ActivateTurnGraphRequest` (`{replaces}`, the active revision as read; 409 where another is active by now). Revalidate and activate a recorded revision. If validation fails, return a new failed revision and keep the active revision. |
| `GET /api/turn-graph/diff/{from}/{to}` | Return a `TurnGraphDiff` of steps, hook attachments, branches and declined placements. |

Revision numbers are unsigned 32-bit integers. A malformed revision number
returns 422 and an unknown revision returns 404. Wire types are defined in
`swage_protocol::client::turn_graph`.

## Hosted documentation

The gateway compiles the agent-facing documentation set (`agent-docs/`) into
the binary (`crate::shipped_docs`) and serves it read-only. Documents are
addressed by name — the file stem of the source under `agent-docs/`. The set
is flat: no subdirectories.

| Route | Response |
|---|---|
| `GET /api/docs` | `DocumentListResponse`: each document's `name`, `title`, and `description` |
| `GET /api/docs/{name}` | `DocumentResponse`: the document's Markdown body, front matter included |

The `reference_read` tool (`tool/reference_read.rs`) exposes this to agents: call with
no arguments to list the documents with descriptions; call with a name as `reference` to
read one. A document longer than the tool's output limit pages by byte offset
(`offset_bytes`), the same continuation shape `url_fetch` uses. On the
local device, the tool executes in the gateway process
(`requires_device_execution: true`).

## Voice capabilities

`GET /api/voice/capabilities` returns a `VoiceCapabilitiesResponse`
(`swage-protocol::client::voice`):

| Field | Type | Meaning |
|---|---|---|
| `transcription` | bool | Whether speech-to-text is available |
| `synthesis` | bool | Whether text-to-speech is available |
| `default_voice` | string or null | The default synthesis voice (e.g. `"alloy"`) |
| `supported_voices` | string[] | Available synthesis voices |
| `unavailable_reason` | optional string | A configuration gap or recorded failure; omitted when no reason is available |

`unavailable_reason` can identify a missing or undecided voice provider,
unavailable credentials, an incompatible provider protocol, or an unset
`[voice]` model id. For a configured speech model, an unchecked status gives
a reason directing the operator to check the model in Voice settings. A
recorded speech failure returns its reason. Synthesis is advertised once
the configured speech model's status is `Available`. See
[Agents and permissions — Voice configuration](agents-and-permissions.md#voice-configuration)
for the configuration keys.

The voice routes (`POST /api/voice/transcriptions`, `POST /api/voice/speech`)
use the configured model ids against the voice provider's OpenAI-protocol
audio endpoints. The transcription route checks the advertised capability
first and returns 422 `validation_error` when transcription is unavailable.
The speech route does not: it refuses only empty `text` (422) and otherwise
sends the request, so a caller can check an unproven speech model or retry
after a failure. A provider failure answers 502 `provider_error`, and so does
a missing `speech_model` or voice provider, where nothing is sent. A success
makes synthesis available until a request fails or the voice provider is built
again, as at a gateway start or a change to the voice settings, the provider
or its key.

## Gateway tools

Built-in tools are in `crates/swage-gateway/src/tool/`. The executor
dispatches to a non-local device before consulting
`Tool::requires_device_execution`. A session on a paired device is offered
only the tools the connected device advertised
(`build_gateway_advertisement_filter`), none while its folders lie outside the
device's workspace roots, and no plugin tools; a call to another fails with
`device '<id>' does not expose tool '<tool>'`. In the local path, `true`
executes the tool in the gateway process. The default `false` permits the
sandbox execution strategy. A tool with secret parameters also stays in the
gateway locally. `shell` is the sandbox-eligible built-in tool.
`python_execute` runs in the gateway and starts its program under the turn's
sandbox.

Use the tool definition supplied with the current turn for its exact
argument schema and required fields. Tool availability depends on the
turn's grants and installed capabilities.

### Filesystem

Gateway paths beginning `~/` resolve under `HOME` when set. Use `./~/`
for a literal directory called `~` in the working directory. Supply absolute
paths on paired devices. Device writes using `~/` are refused.

| Tool | Use |
|---|---|
| `file_read` | Read `path` from `start_line` (one-based) for up to `line_count` lines. Use `offset_bytes` instead of `start_line` for continuations. A picture (PNG, JPEG, GIF, WebP) is the result's `images` entry. In a PDF, `page` (one-based) and `page_count` choose pages and `as_pictures` returns them drawn. |
| `file_write` | Write `content` at `path`. |
| `file_edit` | Apply `changes` containing a `path` and an `edits` list to each file. |
| `shell` | Run `command` under the turn’s execution policy. |
| `shell_read_only` | Run `command` held to reading the turn's folders (`tool/looking_shell.rs`). Every grant of a file tool brings it. |
| `shell_list_only` | Run `command` held to listing the turn's folders: names, and no contents but the session's own saved output. Every grant of a file tool brings it. |
| `python_execute` | Run `code` under the turn’s execution policy. |

Find files, and text in them, from a shell with `rg`: `rg 'pattern'` searches
with a regular expression, `rg --files -g '*.rs'` lists by name, `-l` gives
one path per matching file, `-F` takes the pattern literally. Hidden files and
those a `.gitignore` names are passed over without `--hidden` or
`--no-ignore`, save any that a `-g` pattern matches. `rg` is ripgrep, vendored as a library (`vendor/ripgrep`) and
run by the gateway's own executable under that name (`programs.rs`); a `rg`
already on the command's `PATH` is used instead. A paired
device running this release has it too.

`shell_read_only` and `shell_list_only` confine themselves, in or out of the sandbox
(`SandboxPolicy::looks_only`, `swage_sandbox::looking_shell`): Landlock leaves
readable `LookOnly::places` and the machine's program directories, listable
`LookOnly::listed` (and `LookOnly::closed`, whose files cannot be read),
writable nothing, and a seccomp filter refuses sockets and
changes to a file's metadata. Where the kernel lacks what that takes
(`KernelRefusals::holds_to_looking`) a call takes one `rg` or `ls` command and
no shell syntax (`tool/lone_command.rs`), without reading system files. The
gateway's own executable runs it as the bundled ripgrep or its own listing,
and checks each path it opens itself (`swage_sandbox::held_program`,
`ripgrep::main_held`): `ls` and `rg --files` need a folder to be listable
(reading only ignore files that are themselves readable), a content search
with `rg` needs it readable, and the one pipe taken is
`tail -c +N -- <path> | head -c M`, the command a result's follow-up gives to
continue a saved result, which needs the saved file readable. For a session
on a paired device, that device's kernel decides, and the device checks the
command. Name a further folder in `needs` as `folder.read:<path>`. Each is
unlisted, and still callable, beside a shell that does more and runs without
asking.

`permission.rs` reads `file_list` and `file_search`, tools of 0.4.0 and
earlier, as `shell_list_only` and `shell_read_only` in every rule: allow,
deny, approval and bundle (including a bundle that shares either old name).
A denial of `file_read` or `file_list` also withholds `shell_read_only`,
including under `*`, except where `file_search` or `shell_read_only` itself
grants it (`permission::withholds`). A review asked for on `file_read`,
`file_list` or `shell_list_only` holds for `shell_read_only` too, with each
tool checked against its own remembered answers.

Only fields declared by the producer as continuations are adapted. A saved
text read uses `file_read` or a shell the agent holds (`Tool::stands_in_for`),
preferring a call that goes ahead without asking on the target machine.
Where neither can read it, the field is absent.

Python defaults to 300 seconds, web search and URL fetch to 120. `[tools.python_execute].timeout_secs` sets the Python default.
Pass `timeout_secs` (1–3,600) to override one of these calls.
`file_read` tells a picture or a PDF by its first kilobyte
(`read_opened` in `tool/file_read.rs`). A picture some provider would refuse
(`can_be_sent` in `tool/picture.rs`: > 3.75 MiB, which is 5 MB as base64, or a
side > 8000 pixels) is returned as a smaller copy (`smaller_copy`: ≤ 1568
pixels and 1.7 megapixels, turned by its EXIF orientation, JPEG, or PNG where
it is see-through), or described where none can be made (damaged, > 256 MiB, or
past the decoder's memory limit). `tool/pdf.rs` reads the PDF
(≤ 256 MiB, held in memory, on a thread of its own, so that a panic in the
reader is a failed call): text by where glyphs stand, or pages drawn as PNG.
Text keeps the order it is drawn in, so columns are read one after the other;
a word or link drawn apart from its line is put back into it
(`Stretch::take_in`), and a line written from right to left is turned into
reading order (`as_read`). A page most of whose glyphs name no letter counts
as one with no text.
PDF text is headed page by page. Its `follow_up` counts `offset_bytes` from
the start of the `page` it names, and the result has `total_pages` and
`pages_without_text` in place of the byte counts. Pages asked for that hold
no text at all come drawn. A drawn result has one page, or up to three where
`page_count` asks for more, together ≤ 5 MiB past the first, the `page` of
each in its `images` entry, and a `follow_up` for the next. It has no more than the turn's model is sent
(`ToolContext::result_images_carried`, which goes with a call to a paired
machine). Every other binary file is refused.
`max_output_bytes` can reduce a page of file, web, documentation,
reference material or stored tool output below the configured `[tools]`
limit (default 100,000 bytes). Follow `follow_up` for the next
page, which can repeat a fetch. An HTML `url_fetch` result has no
`follow_up` and refuses a positive `offset_bytes`; it reports the saved raw
body in `raw_body_artifact_path`, and where the body ran past the part
rendered (`truncated: true`, `total_bytes`), `raw_body_follow_up` is a
`file_read` call that opens the saved body at its start; follow that call's
own `follow_up` for the rest.

Python keeps `output` on failure (`success: false`), with `traceback`
for exceptions. Stop and time limits set `partial`, and a time limit
also sets `timed_out`; either ends every process the program started, and
what a program leaves running ends when it finishes. `shell` ends only the
command's process group: a process that left it, as `setsid` does, runs on.
A program that finished but whose interpreter then exited abnormally is
`success: false` and `partial`, with the reason in `diagnostic`.
A stopped program that cannot answer within the Stop's moment returns
no printout, though what it changed stays changed. A printout that
could not all be collected sets `partial` and `output_incomplete`, the
reason. Waiting for a nested tool does not count towards that limit,
and a nested call running when the program is stopped is stopped too,
keeping its output on its own record. A long printout is saved at
`stdout_artifact_path` as the bytes the program wrote, with a
`follow_up` to read the rest unless it is not plain text: a NUL byte
anywhere, or text `file_read` would refuse. A printout holding bytes
that are not UTF-8, however short, shows them replaced in `output`, sets
`stdout_not_utf8`, and is saved exactly at `stdout_artifact_path`.
The Python `swage` functions take the direct tools’ optional arguments
by name, including `justification` for file operations. A failed nested
call raises `swage.ToolError`, whose `result` holds any returned data.

### Browser

| Tool | Use |
|---|---|
| `browser_navigate` | Open a URL. This and the others below are offered where a browser is installed. |
| `browser_snapshot` | Inspect the current page. |
| `browser_act` | Click, type, select or scroll on the current page. |
| `browser_hand_over` | Ask the person to use the current page themselves, for the `reason` given, and wait until they hand it back. |

Set `action` to `click`, `type`, `select` or `scroll`. Use the latest
snapshot's `ref` to click an element, type `text` into a field or choose
an `option` by exact label or value. To scroll, pass `direction` (`up` or
`down`) or bring an element into view by passing its `ref`. The
`browser_actions` permission bundle grants `browser_act`. A `text` that is
a `secret://` reference is typed as the secret's value, only where
[its scope covers the page](#where-a-tool-may-use-a-secret).

A page showing a JavaScript dialog (`alert`, `confirm`, `prompt` or the
`beforeunload` question) answers nothing else until the dialog is answered, so
the call that met it returns at once with the dialog as its snapshot: an
`alertdialog` with the dialog's message, a `button` for each answer and, for a
`prompt`, a `textbox`, each with a `ref`. `click` and `type` on those refs
answer it, with the effect and the approval those actions always have; `submit`
on the `textbox` accepts. The result is the page after the answer, or its next
dialog. Until then `browser_navigate` and any other action are refused before
they run; `browser_snapshot` returns the dialog again, and `browser_hand_over`
gives it to the person with the page. An address opened from a page that asks
whether to be left opens once its `Leave` is clicked. The call's audit event
holds the dialog under `message_box`. The address shown with a dialog is
the document's own. An empty window or inline frame with an inherited
site names that site. A window's document requests go through the opener's
site decision in `watch_browser`. Showing or answering a dialog requires
a fresh check of its site and is refused if the site is unknown.
`browser/message_box.rs` listens for the
dialogs of every page and of the windows it opens, for the agent and the
person alike (`MessageBoxes`): a window's dialog holds up its opener too. A
dialog is told of once, as it opens, so each window is held before anything in
it runs until it is listened to (`DevToolsPipe::hold_windows`,
`ListenedPages::listen_to_windows`). A window that cannot reach its opener
(`noopener`, as a `target="_blank"` link opens) starts no renderer while it is
held, so it is not held; a dialog it shows as its document first loads can go
unheard, and holds up nothing but that window.

`browser_hand_over` raises a `sign_in` question on every preset, and where
permissions are skipped (`TurnApprovalScope::asks_for_a_tool`), and returns a
snapshot of the page once the person hands it back. It is refused, with nobody
asked, in an unattended turn and where the session has no website open. While
the person has a session's page, because of this or because they took it
unasked, every browser call of that session is refused before it runs
(`PageUse::with_person` in `browser/session_pages.rs`).

#### Pages the person uses

`browser/person.rs` gives the person a page through the client API, which no
agent's tool reaches (`GET` and `POST /api/browser-pages`,
`GET /api/browser-pages/{id}/view`, `POST /api/browser-pages/{id}/input` and
`/close`; wire types in `swage-protocol`'s `client/browser_page.rs`):

- Opening with a `session_id` takes that session's page as it stands, or
  opens `address` where it has none. Without one the page belongs to no
  session. A page already taken is the same page again, so it can be carried
  on from another device.
- A view holds a picture and the page's parts, read by a script in an isolated
  world of the document (`person/read_parts.js`). `view?seen=<stamp>` waits up
  to 20 seconds for a view with another stamp. Frames of other origins and
  closed shadow roots are in the picture alone. `parts_missing` says so of
  such a frame, a file input, a list of more than 400 options and a page of
  more than 600 parts, and not of a closed shadow root. A field with no name
  has its `place` among the boxes of its code, or else among the unnamed fields
  of its form.
- Inputs are pointer, wheel, key and text events, or act on a part by its
  `reference`. `text` with `into` gives that field the cursor where it has
  lost it and checks it before each stroke. Both `text` and `fill` follow
  the cursor to the next box of a recognised code. The first input that cannot be done ends
  the request, and the response tells how far it got: `done` inputs, `typed`
  characters of the `text` after them, and `stopped`, the reason in words for
  the person. A window the page opens is shown in its place. A JavaScript
  dialog of the page or of any of its windows takes the place of the view's
  picture and parts, and `answer_dialog` names it by its `id`.
- The person may open any `http` or `https` address except the gateway's own.
  Handing a page back gives its host to the session (`BrowserHost::give_site`),
  as a remembered `site` answer would (`SessionAnswers::load`): every later call
  of the person's own work there has it, on every preset and after a change of
  preset, until the gateway restarts, a settings save changes `binary_path` or
  `process_idle_secs` under `[tools.browser]`, or an answer about the host is
  forgotten.
  Work another agent handed to the session is held to that agent's account. A
  page handed back to a `browser_hand_over` call that such work made gives it
  the host for the rest of the turn.
- Closing with `finished` hands a session's page back and allows the waiting
  `sign_in` question; with a window of the page's open or a dialog showing it
  is refused (`validation_error`) and the page stays the person's. Where
  handover fails after that, the question is allowed but the page closes
  and the tool reports that the person finished without a readable page. Closing
  without it closes the page and refuses the question. A page not viewed for
  30 minutes is closed, and the question expires. No other answer allows the
  question: `approved` on it is refused by every route
  (`approval_scope::decide_approval`).
- The timer of a `sign_in` question stands still while the person has the
  page (`ToolQuestion::under_way`, `QuestionClock`), and its stored
  `timeout_at` is null meanwhile.
- Where the browser stops, or the page is gone some other way before it is
  handed back, the question is taken back at once (`ToolQuestion::gone`,
  `PageUse::gone`): it expires with that reason, `approval_expired` carries
  the policy `reject`, and the call fails while its turn goes on, whatever
  the timeout policy. An ending the person gave the page first is told before
  that. A page closed by the person answers only the questions that waited
  as it began to close.
- What the agent is kept from is decided by the field typed in
  (`person/field_kind.js`), asked before and after the typing, in Swage's
  isolated world of the document, which the page's scripts can neither see nor
  answer for. That world remembers a field once kept, so it stays kept whatever
  the page makes of it. Kept: a password field, one that was one earlier or
  that hides its text, `autocomplete` of `one-time-code`, `current-password`
  or `new-password`, a field for digits (by `type`, `inputmode` or a `pattern`
  that takes nothing else) or one character with no `autocomplete` purpose, a
  JavaScript prompt, and anywhere a script cannot find the field, as in a
  frame of another origin. Everything else is read as the page shows it.
- What is kept is held in memory only: each run of keys, and what the field
  held whenever the person left off typing in it
  (`PersonPage::leave_off_typing`), since a correction makes the value none of
  the runs. A code spread over single-character fields is held as those fields
  have it together, worked out before each character is typed, since the last
  may take the page away (`CursorField::boxes`). When the page is handed back,
  strings of four characters or more join `SiteGate::typed_secrets`. Fields of
  those kinds left filled are masked by element, and no screenshot is taken
  while one is on the page (`PageSession::kept_fields`). A field restored
  later, even in another document, is masked where it is of those kinds
  and holds what was typed (`keep_fields_drawn_again`).
- No screenshot is taken for as long as the page is open
  (`PageSession::no_pictures`) once a kept value went into a frame or a
  JavaScript prompt, is shorter than four characters, or went into fields that
  take fewer or a recognised group of code boxes. A frame that cannot be
  read keeps a screenshot back only on the document that was handed back.
  After a secret the agent had entered, this applies on every later one too
  (`SiteGate::entered_secret`).
- What the page does to a value itself is not followed: cut, spaced, recased or
  copied to an unmarked field and corrected there, it is read. The person is
  told so beside the button that hands the page back.
- The inputs themselves are neither recorded nor logged: the debug output of
  these requests names their kind alone, and the log filter caps the
  browser's transport libraries at `info`, below the level at which they
  write messages (`startup.rs::build_log_filter`). What was typed and is not
  kept from the agent is recorded where the agent then reads it, in the
  tool's result and the full snapshot's file, as any page's text is.
- `browser_page_taken` and `browser_page_returned` audit events (entity kind
  `browser_page`) record the site's origin, whether it was finished, handed
  back or left unused, and how long it was open.

Chromium starts with `--restore-last-session`, which keeps cookies that name
no end date across a restart; the saved tabs themselves are deleted first
(`forget_open_tabs`), so none reopens.

Each browser tool returns a text accessibility snapshot. Over `max_snapshot_bytes`
(`[tools.browser]`, default `40000`) the snapshot is elided
(`truncate_snapshot` in `browser/render.rs`):

- Each elided subtree becomes one line,
  `... (N nodes elided - full snapshot saved)`, until the output fits; the
  full snapshot is written as an artefact (see
  [Workspace tool output](#workspace-tool-output)).
- Never elided: the root, single-node subtrees, and any subtree holding
  the opening paragraph of the `main` or `article` landmark.
- Elision order: under the default `page-outline` priority, subtrees with
  no heading or navigation before those with one; then subtrees with no
  interactive element before those with one; then deeper first; then
  heavier first. The `interactive` priority drops the first criterion (see
  `browser.snapshot_priority` in
  [Experimentation controls](agents-and-permissions.md#experimentation-controls)).
- Output still over the limit is cut at the tail.
- A page with no accessibility content (`PreparedSnapshot::has_page_content`
  false) is read with `read_dom_snapshot` and rendered flat
  (`render_dom_snapshot`): one `- role "name" state ref=` line per node,
  cut at the tail by `tail_truncate` with
  `... (snapshot truncated - full snapshot saved)`; no subtree is elided,
  nothing is protected, and `browser.snapshot_priority` is neither drawn
  nor checked.

### Knowledge base

| Tool | Use |
|---|---|
| `knowledge_search` | A `query` searches evidence (grant `knowledge_search`), returning passages with `citable`. With `search_in: "cards"`, search the cards or omit the query for the newest cards (grant `knowledge_orient`). With both grants, an empty call gives that overview. |
| `knowledge_record` | Record a source-backed observation. |
| `knowledge_curate` | Mark a captured observation as duplicate, superseded or stale. |
| `knowledge_cite` | Record a verified citation using the observation, version and exact quote. |
| `knowledge_curate_orientation` | Author, supersede or retire orientation cards. |

### Workflow

The tools under `tool/workflows` and `tool/workflow_run.rs` are available
independently of Workflow Authoring. Each projects its definition from the
grants the caller holds. `swage-tool/src/operation/workflows.rs` maps the
arguments to the grant, effect and approval subject before execution.
Former calls keep their arguments and results. For the grants see
[workflow permissions](../docs/agents-and-permissions.md#tools-outside-the-bundle).

| Tool | Use |
|---|---|
| `workflow_run` | Start a workflow: exactly one of `name`, a saved one, or `source`, JavaScript to run once unsaved; optional `args`, `budget` and `wait`. `wait: true` returns when the run first leaves `running`, or after ten minutes. |
| `workflow_scripts` | `list` workflows available to the session, `read` a saved script by name, `save` or `update` one in the session's topic. |
| `workflow_inspect` | List runs and unacknowledged endings, read one run by `run_id`, with worker and event pages, or its terminal account with `view: "ending"`. `topic_id` for a listing or `any_topic: true` for one run selects the separate `workflow` grant. With that grant `view: "journal"` reads the whole run. |
| `workflow_control` | `answer` a question by `question_id` and `verdict`, `post_event` with `kind` and `payload`, `stop` or `resume` a run. `for_person: true` on an answer or event needs `workflow_question` and a fresh approval. |
| `model_list` | `model_list.rs` — the model the conversation is on (`conversation_model`) and the calling agent's model catalogue: ids, aliases, provider model name, vendor family (`ModelFamily` in `swage-context`), and the effort levels each serves (`effort_levels`, from `turn::runtime_launch::effort_capability_for_model`). |

### Surfaces and delivery

| Tool | Use |
|---|---|
| `surface_read` | List the session's surfaces or open one by id or exact title with its page address, modules, revisions and open notes. The `surface` grant adds `session_id` and `resolved_notes`. |
| `surface_write` | Create, rename, append, edit one passage, rewrite, move, remove, annotate, resolve or save a new library entry. The `surface` grant adds other sessions, note edits and removal, and restoration of modules and notes. |
| `surface_library` | List summaries, optionally by tag, with topic matches first, or add a copy. The `surface` grant adds copies in other sessions and opening, updating and deleting saved entries. |

### Scheduling

| Tool | Use |
|---|---|
| `schedule` | Manage scheduled work: create, list, update, pause, resume, remove; `run_now` starts one run outside the schedule's timing as the Schedules page's Run now does (`schedule::fire_now`), and answers with that run once it is under way (`started`), or `skipped`, `stopped` or `failed` where it never began, waiting no more than 10 seconds for a script (`RUN_NOW_WAIT`); a run already over answers `finished`, and one still pending says what it waits for; `stop_script` stops the script that the schedule named by `schedule_id` is running, and with it that run; `send_again` sends what the run named by `run_id` could not send, and what may not have arrived once nothing else is left, or sends to the one destination whose `position` is given as `destination` (`schedule::send_run_again`); `runs` lists the schedule's recorded runs. A cron expression starts with seconds and is evaluated in UTC; a one-shot `at` is RFC 3339. |
| `wake_me_later` | Schedule a later wake for this session. |

### Definition authoring

| Tool | Purpose |
|---|---|
| `agent_definition` | Create, update, list or delete named agents selectable for future sessions; see [Creating and editing definitions](agents-and-permissions.md#creating-and-editing-definitions) for the grant, fields and limits |
| `task_definition` | Create or replace (`upsert`), list or delete reusable delegated work contracts; these do not appear in the new-session picker. An upsert replaces the whole definition, so omitted fields are cleared. |

### Configuration

`model_provider`, `topic`, `conversation`, `conversation_turn`,
`pending_question`,
`security_settings`, `plugin_settings`, `settings`, `skill`, `channel`,
`turn_graph`, `secret`, `remembered_answer` and `recovery_export`: see
[Configuration in conversation](agents-and-permissions.md#configuration-in-conversation).

### Stored logins

| Tool | Use |
|---|---|
| `login` | `list` the logins the turn may use or ask to, each with its standing, its `secret://` reference and no value; `ask` the person to store one, with `name`, `purpose` and optional `kind`, `username` and `site`. See [Logins](#logins). |

### Plugins

| Tool | Use |
|---|---|
| `plugin_package` | `tool/plugin_package/` — `list` (no arguments); `install` with `source_path`; `enable`, `disable` or `remove` with `plugin`; `grant_secret` with `plugin`, `revision`, `secret_name` and `secret_id`; `revoke_secret` with the first three of those. `revision` is the one `list` gives; any other is refused. A secret to grant must be active, managed or saved by Swage in the person's store, owned by `agent`, and scoped `global` or to the plugin. Each change returns `changed`, a sentence, and all but `remove` return `plugin` as `list` shows it. Optional on `install`, `enable` and `disable`: `scope` `topic` (with `topic_id` from the topic list to target another topic; without, the session's topic), `install` (no `topic_id`; every topic that has not switched the plugin off), or, for `install` only, `none` (installs and enables nowhere new). `topic_id` with no `scope` is `scope` `topic` on that topic; `topic_id` with `install` or `none` is refused. Neither `scope` nor `topic_id`: the session's topic, or the install for a session in the general scope; `scope` `topic` without `topic_id` in the general scope is refused. A `source_path` outside the places the session may read is refused: name it in a shell call's `needs` as `folder.read:<path>` first, which asks the person, then install. Calls `plugin::installation`, the service `/api/plugins` calls; outside the `configuration` bundle |

### Session and memory

| Tool | Use |
|---|---|
| `session_values` | Set or remove a named session value. |
| `session_effort` | `tool/session_effort/` — `read`, or `set` with `effort` (a level or `null`), for the calling session only; see [Configuration in conversation](agents-and-permissions.md#configuration-in-conversation). In the `session-authoring` bundle with `session_values` |
| `skill_activate` | Loads an effective skill by `name`, returns its instructions and directory immediately and activates it for the calling session. While the instructions are already in what the model is sent, it returns `name`, `directory` and `status` without them. Resolve bundled files and scripts against that directory. The gateway gives file tools and sandboxed commands read-only access to the active directory without a location prompt. Where review is required, remembering approval for activation or a standalone sandboxed script covers the skill in that directory, also after its files change. Use a single `shell` call with an absolute script path and literal arguments, optionally prefixed by `sh`, `bash`, `python`, `python3`, `node`, `ruby` or `perl`; behind an interpreter the script must sit under the skill's `scripts/` or end in `.sh`, `.bash`, `.py`, `.js`, `.mjs`, `.cjs`, `.rb` or `.pl`. Such a review asks about the `skill` question subject ([Questions and remembered answers](agents-and-permissions.md#questions-and-remembered-answers)) only in a sandboxed turn (`GatewayExecutionStrategy::review_subject`); in an unsandboxed turn the same call is asked about as an ordinary `tool_call`, and a remembered skill answer does not cover it. The gateway runs a read-only copy, checked against the version that was asked about. Compound commands, remote or unconfined execution and bundles that cannot be copied safely retain ordinary tool review. The orientation lists the names and descriptions that fit. With `list_from` in place of `name`, the call returns a page of names and descriptions from that position (counting from 1) and loads nothing. The tools channel's `skills_loaded` event and the recorded message part of the same name identify the skills included at assembly. |
| `memory_read` | `memory.rs` — reads a memory entry by its reference (`general/...` or `topic/...`); offered to every session |
| `memory_write` | `memory.rs` — replaces an entry whole; held by the platform's memory curator alone, withheld from every other agent; takes the `revision` its body was built from, as `memory_read` or its own last write returned it, and is refused with nothing changed unless the entry still stands at that revision, or, given none, unless no entry stands (`memory/revision.rs`) |
| `memory_save` | `memory.rs` — adds to an entry or opens one, citing the operator message the turn answers; `Tool::person_conversation_only` |
| `memory_edit` | `memory.rs` — replaces or removes one quoted passage of an entry, citing the operator message for new text; `Tool::person_conversation_only` |
| `memory_delete` | `memory.rs` — removes an entry whole and returns what it held, recorded as `memory_entry_deleted`; `Tool::person_conversation_only` |

### Email

`email` ships off. Enable in **Settings → Skills** and activate with
`skill_activate`. Follow the skill’s `references/setup.md` for a separate
Himalaya 3 installation in `~/.local/share/swage-email`. Preserve the
person’s own installation. Use a global login with `swage-login` or an
existing password command. For webmail, hand sign-in to the person with
`browser_hand_over`. Only test mail servers have been tried.

A request to send, reply or forward authorises sending, subject to tool
and login permissions. For Himalaya 3, see **Send** in the `email` skill’s
`SKILL.md` for the full `himalaya --json message compose`, `reply` and
`forward` commands. Use `--send` to send. For a requested draft replace
`--send` with `--save drafts`.

`"sent": true` confirms sending even if filing the Sent copy fails.
An interrupted send with no receipt is uncertain. A missing Sent copy
alone does not establish failure.

### Delegation

| Tool | Use |
|---|---|
| `delegate` | `swage-tool::delegate` — dispatches a child turn to a named agent that `admit_named_agent` admits (the default `gateway` or a selectable definition visible in the topic; see [Effective agent registry](agents-and-permissions.md#effective-agent-registry)); the child also runs under that agent's configuration layer (`turn/delegation.rs`). Its model comes from `settle_child_model` (`turn/delegated_model.rs`): a model named for the work, else the Light work model where `light_work` is set on the call or the agent's definition and one is offered, else the conversation's model with the effort it chose. A continued named child keeps its first selection and does not read `light_work`. `completion_mode` is `detach` unless the call says `wait`. |
| `delegate_wait` | `tool/delegate_control.rs` — waits for any or all of the running helpers its thread sent, up to a time limit, and answers with their results. Runs in reply order, so it finds those sent before it in the same reply. Allowed wherever `delegate` is. |
| `delegate_stop` | `tool/delegate_control.rs` — stops one running helper its thread sent, also in reply order. Allowed wherever `delegate` is. |

How a detached child's result travels (`turn/detached_delivery.rs`). It is an
`agent_messages` row of kind `result` that names its parent's session and
thread. Its heading tells helpers of one agent apart by `child` name, or by
delegation id where there is none. `last_helper_result` finds a finished helper
by name, session id or delegation id, which is how both tools answer for it:
one whose result was for the thread, or was in the history it was branched with.
A name goes back to its child in the same way (`resolve_named_child`): the
session's `delegated_children` keeps every child a name was given to, recorded
before the child begins, and a thread's is the latest that one of its own turns
gave work.
A result has no deadline, and leaves the mailbox in the write that uses it:

- **A turn is running on the thread.** `HelperResults` (`turn/steering.rs`)
  offers it through `RequestInputs` before each model request, or, for an
  installed program, as `installed_program/inputs.rs` polls. The receipt that
  settles a person's correction settles it (`delegation_offers`,
  `settle_delegation`). A provider served by a plugin reports nothing to settle
  it by, so there it counts as sent once the request has left for the plugin.
- **A `delegate_wait` is waiting.** It gives the results as its answer. They
  stay in the mailbox while it waits, so a wait that is stopped, or that Swage
  closes on, has taken none. As it ends, `delegation_answers` keeps them for
  its call, and `write_call_settlement` takes them out in the write that
  records the call's success. Any other ending leaves them waiting.
- **The thread is idle.** `enqueue_helper_result` queues it as the input of a
  turn that goes on from the one that sent the helper
  (`resumption::with_helper_result`): its limits, attendance and destinations.
  Queued input for the thread goes first. It is only recorded
  (`append_helper_result`) where the last turn or the sending one was stopped,
  the helper itself was, the conversation was after the sending turn began, the
  sending turn was a schedule's or was given up on an unanswered question
  (`leads_on`), its branch was abandoned, or the last `MOST_FAILED_ATTEMPTS`
  turns that sent helpers had nothing but failures back.
- **The turn answers to a caller** (a schedule, a workflow, a delegating agent):
  `PendingTurnHelpers` holds it open until its helpers end. An installed program
  is then handed their results as the next prompt of its conversation.
- **Swage was closed.** Startup writes the result of each helper that has none
  (`shutdown.rs`, `answer_for_helpers`), from the child turn its delegation
  names (`_turn_id`), and then delivers all that wait
  (`deliver_waiting_at_startup`). A result that had left the queue for a turn
  that never admitted it goes back there (`put_back_unreached_results`).

A result that a `MessageReceive` hook blocks travels the same way: the agent is
given why it was kept from it instead (`as_given`), and the write that records
that takes the result out of the mailbox as failed.

A Stop of a conversation is an audit event of the session, `stop_requested`,
written before anything is stopped (`record_conversation_stopped`), so it holds
over a restart. What the queue holds from before it does not run by itself
(`sessions_with_queue_to_run`): work that would go on from what was stopped is
taken out, a helper's result among it recorded in its thread
(`take_stopped_continuations`), and the person's own messages wait for their
next one. Startup ends a turn that was stopped, or whose work was, as cancelled
and never resumes it (`end_stopped_turn`). Where the event cannot be written the
work is stopped all the same, the caller is answered with an error that says so,
and the write is tried again until it holds (`keep_recording_stop`).

`POST /api/conversations/{id}/cancel` stops a conversation and its helpers. With
`turn_id` it stops that turn alone, as the **Stop** beside a helper's task does,
and answers 409 where the conversation has gone on to another.

### External

| Tool | Use |
|---|---|
| `url_fetch` | Fetch content from a URL. A local or private address names its `site:` (`Destination` in `tool/url_fetch.rs`). Where `waits_for_yes` applies, fetching a site on it requires the person's permission even at a public address or on a redirect. |
| `web_search` | Search through the configured provider. `page` counts from 1 and `max_results` defaults to ten per page. |

### Reading by reference

| Tool | Use |
|---|---|
| `reference_read` | `reference` selects a [document](#hosted-documentation) by name (omit to list), active [material](#reference-material) by id or a finished result of this conversation by `full_result_ref`. Each part except the last includes `follow_up`. The grants are `docs_read`, `material_read` and `tool_result_read` respectively, or `reference_read` for all three. |

### Images in tool results

Contract (`swage-tool/src/result_images.rs`): a tool's JSON result object
may carry `images`, an array of `{path}` or `{data, media_type?}` entries,
defined once as `swage_protocol::plugin::ReturnedImage` and published in
the source repository's `crates/swage-protocol/schema/plugin-process.json` as
the `images` of a process's `result` value
(`ToolResultValue`); the result's other fields stay open.

- `GatewayExecutionStrategy::execute` (`tool_executor.rs`) builds the call's
  `GatewayToolContext` (`refresh_attachment_roots` included), runs the call
  under it, and then calls `save_result_images` (`tool/result_images.rs`) with
  that same context, for every call, built-in or plugin.
  `result_image_sources_except` takes the source of each entry not already
  settled: a `{data}` entry is decoded (and loses `data`); a `{path}` entry is
  resolved once by `resolve_context_path`, the file tools' resolver, so the
  call's working directory, allowed and attached paths, tool output and
  private places decide it exactly as for `file_read` (no tool grant is
  consulted: a session without `file_read` still has the image read), and read
  as a regular file (`O_NONBLOCK`, ≤ 5 MiB). A call that ran on a remote
  device (`remote_device`) reads no named path: the entry is marked, as the
  file is on the device. `ResultImage::check` sniffs the bytes
  (`swage_core::sniff_image`: PNG, JPEG, GIF, WebP; ≤ 5 MiB), the copy is
  written through `create_pending_tool_output_artifact` as `image-<n>.<ext>`
  in the call's tool-output directory, and `settle_result_image` rewrites the
  entry to `{path, media_type, width?, height?}` naming the copy's absolute
  path; a refused entry keeps the tool's path and gains `not_attached:
  <reason>`. The copy's path is made absolute (`std::path::absolute`), and
  `effective_root_path` makes a relative `SWAGE_HOME` absolute, since a later
  request reads only an absolute path. A write that fails or is dropped
  removes its file where it can (`PendingToolOutput`'s drop); a gateway killed
  mid-write leaves it.
- After the call hook's `after_dispatch` (the turn graph's steps after tool
  dispatch, a plugin's included), the dispatcher hands the result to
  `ToolExecutionStrategy::settle_hooked_result`; the gateway strategy runs
  `save_result_images` again (`SavedBy::Hook`) under the same file access,
  saving each entry a step added as `step-image-<uuid>-<n>.<ext>` and leaving
  those that already name a copy in this call's tool output or carry
  `not_attached`.
- The agent loop (`swage-agent/src/agent.rs`, `take_result_images`) takes the
  settled entries with `settled_result_images` (an entry still holding `data`
  is marked `not saved`). Where the turn carries no result images to its model
  (`result_images_carried`), a result with images gains `images_not_shown`
  (`note_images_not_shown`). The result is the stored record and the `ToolEnd`
  content; a record that cannot be settled drops the call's images with its
  result. An installed program's call is handed its images at once, with their
  bytes (`HostedToolResult.images`, `load_carried_images`, the last
  `result_images_carried` of them), which the tool link sends as MCP `image`
  items (`installed_program/link.rs`); Codex's models read none, so it has
  text and `images_not_shown`. An image left out is named in the text it is
  handed (`carry_result_images`, below). Otherwise each image becomes a
  `ToolResultImage` on the round's
  `ToolReplayPart::ToolResult` (`images`, `data: None`), attached by its
  result's place in the round (`ChatMessage::with_images_at_result`), since
  calls can share an id.
- History rebuild (`turn/history.rs`, `record_result_images`) recovers the
  same entries from each stored record's result, and `with_image_paths`
  names on a line before the replay any path its stored preview cut off
  (`names_path`: the path as a whole JSON string, quoted plainly or with
  the escaped quotes of an envelope's preview). A result
  replayed as `REDACTED_SECRET` carries no images, and an image whose path
  now holds a registered secret is left out.
- In the main agent loop only (the turn graph has no tool step of its own: a
  step after tool dispatch adds images through `settle_hooked_result`, as
  above; a step before the model call adds them as `data` entries on a
  `tool_result` part, saved as `model-step-image-<n>.<ext>` under
  `<turn_id>/model-step-<uuid>/`, the result's text gaining `Images saved by
  this step: <paths>` or `Image N was not attached: <reason>.`; a slot or hook
  handler's `swage.callTool` is refused by `SlotHost`),
  `Agent::carry_recent_result_images` runs on the assembled context before the
  compaction threshold check (where `AgentConfig.reads_images` is false —
  `turn_reads_images`, the routed model answering no — the context is measured
  as `ChatMessage::without_images` instead), and in `consume_provider_stream`
  on the messages each request sends, after the before-model steps. It calls
  `swage_core::carry_recent_result_images`, which loads the newest
  `AgentConfig.recent_result_images` images (`load_saved_result_image`: read
  only where the path, links resolved, lies under the turn's
  `<tool_output_directory or working_directory>/.swage/tool-output`, as a
  regular file opened with `O_NONBLOCK`, size cap, re-sniff) as base64 `data`
  and clears `data` on the rest. Each result's text gains a line for every
  image of it that goes without its bytes, taken out again where a later
  request carries it (`carry_result_images`); a result with
  `images_not_shown` gains none while none of its images is carried. The
  stored record has no such line. `ChatMessage::without_images` and
  `transcript_for_model_context` add them too. The count is `turn_recent_result_images`:
  zero where the session model reads none, else `[tools]
  recent_result_images`, else the session's draw at
  `turn.recent_result_images` (`LOCATION_RECENT_RESULT_IMAGES`, only the
  authored variant `AUTHORED_RECENT_RESULT_IMAGES` = 3 registered), drawn only
  where `recent_result_images_drawn` says the count is open.
- A delegated child's tool-output directory is named `delegation-<uuid>`
  before the child's session exists, so the child's session records it
  (`TOOL_OUTPUT_DIRECTORY_METADATA_KEY`), and `session_tool_output_directory`
  takes it for a later turn in that session where it is one of the scope's
  managed scratch directories. Explicit context transfer
  (`context_transfer.rs`) carries each message `without_images`, so a
  delegation's stored payload holds no image bytes.
- `ProviderConfig::messages_for_model` gives a model that reads no images
  `ChatMessage::without_images`: attached `ImageUrl` parts become the
  `IMAGE_NOT_SENT` note and result images lose their `data`.
- Adapters emit only images with `data`: Anthropic image blocks after a
  text block in `tool_result.content`; Responses `FunctionOutput::Parts`
  (`input_text` then `input_image`); Gemini `functionResponse.parts`
  (`inlineData`); Chat Completions (`openai`, `openrouter`) a user message
  after the round's tool messages (`tool_result_images_message`) with a text
  part naming each call, then its `image_url` parts.
- Budget: `ChatMessage::image_token_estimate` (`image_token_estimate`:
  scaled to ≤ 1568 px long edge and ≈ 1.15 MP, `ceil(pixels / 750)`, 1600
  when size is unknown) counts attachments and carried result images, in
  `swage-context` `count_messages` and agent compaction's
  `estimated_tokens`, which also counts a quarter of the length of each
  message's text, tool calls (name and arguments) and tool results.

### Administrator commands

Use `administrator_command` in a live gateway turn for non-interactive
`sudo` work on Linux or macOS (untested on macOS). Use `shell` for ordinary
commands. The tool runs outside the sandbox, with working directory `/` and
standard input from `/dev/null`. Omit `sudo` and `ssh` prefixes.

| Argument | Value |
|---|---|
| `command` | Non-empty array of strings. Absolute executable path on the target, then one literal string per argument. No shell expansion. |
| `script` | Absolute path of a readable script on the target, without arguments. Supply exactly one of `script` and `command`. |
| `machine` | Omit for the gateway. Otherwise supply one SSH destination, e.g. `sam@workshop`. ASCII letters, digits and `-_.:@[]%` only, no leading hyphen. |
| `login` | `login:<name>` of the target account’s stored password for `sudo`. Omit for passwordless operation. |
| `timeout_secs` | Optional integer 1–3600. No default deadline. Independent of `shell_timeout_secs`. |

SSH uses the gateway account’s `/usr/bin/ssh` in batch mode, strict host key
checking, no terminal or forwarding. Configure authentication separately.
The target needs `/bin/sh`, trusted Python 3.9+ at `/usr/bin/python3` and
`/usr/bin/sudo`. The account must
be able to read the executable or script, pass `sudo -k -l` for the command
and run the Python supervisor via `sudo`. A rule for the executable alone is
insufficient. Password mode uses `-S` for the check and `-A` with a temporary
askpass executable for the supervisor. Without a login both use `-n`.
Allow execution in the target’s `${TMPDIR:-/tmp}` for askpass and for a
`script` with a shebang. The `sudo -l` check uses the temporary copy in
`script` mode.

Find a unique global password with `login` action `list`. If missing, use
`ask`, kind `password`, with `name` and a `purpose` identifying the account
and computer. Omit `site`. Direct the person to `entered_at` and wait for
confirmation of storage. Never put a password in chat or arguments. The
password must be 1–511 bytes without CR, LF or NUL.

Exact approval matches SSH destination (or local), login ID and
`times_marked` (or no login), argument vector, script path and script
digest where present. It excludes the timeout. Use `script` for a checked
copy, run by its shebang or `/bin/sh`. In `command` mode Swage runs
a checked copy of a recognised script, checking both the original
command and the invocation with the copy against `sudo` policy.
The target checks the executable for a shebang and can identify a script
operand of `sh`, `bash`, `dash`, `ksh` or `zsh`. Do not assume binary
contents, files read by inline code or dependencies are covered. Only
the person can select any command for the same destination and login.
A command approval grants no separate login access.

For `schedule` actions `create` and `update`, put one such object per
command and destination in `administrator_commands`. Include the same
arguments and when to call the tool in `message`. Declaration requests
permission without running the commands. Inspection can connect over SSH
before approval. Allow up to 15 seconds per check. A schedule can declare
a remote `command` without a digest if the connection times out or SSH
returns 255. That declaration can cover only a binary unless the person
allows any command. A `script` needs its digest at setup.
The schedule’s own `script` cannot make these calls. General
`administrator` in `runs_need` does not grant a concrete command.
Leave a pending call undone and respect a refusal.

Check `success`, `exit_code` (nullable), `output` (stdout then stderr) and
`partial`. If a detached service keeps a stream open after the command
exits, Swage can stop collecting output. The result then sets
`partial: true` and gives the reason in `output_incomplete`. A confirmed
exit code still stands, including `0` with `success: true`.

`stopped` and `timed_out` distinguish Stop from a deadline. On interruption
or loss of contact, read `termination`.

- `ended` confirms exit.
- `ending` acknowledges the interrupt without confirming exit.
- `unconfirmed` leaves execution uncertain if the target lost contact
  before reporting exit. A reported exit code of 255 still stands.

Stop, timeout or control stream EOF triggers SIGINT to the process group.
Allow up to 900 seconds for the command to finish. On exit or expiry the
supervisor sends SIGTERM to the remaining group, then SIGKILL after up to
60 seconds. Linux also tracks orphaned jobs in the same session.
Separate sessions are independent. Before repeating interrupted or failed work, check the target,
including detached services, package state and locks.

### Shell commands

Use [`administrator_command`](#administrator-commands) for
`sudo` locally or over SSH. The following limits apply to `shell`.

`shell` takes `command`, an optional `timeout_secs` (1–3,600 whole
seconds), and an optional `needs`, the names of what the command needs that is
not the turn's own ([what a run may
use](agents-and-permissions.md#what-a-run-may-use)). `timeout_secs` overrides
`[tools].shell_timeout_secs` (default 300) for one call, and is
`tools.shell_timeout_secs` in Settings → Tools and `change_settings`. When Swage
recognises a sandbox error for an unnamed folder, service or site, the
result carries `refused` and `about_refused`. A login fetch refused for
the call is reported even if the command suppresses the error. Python
exposes `swage.shell(command, timeout_secs=None, *, needs=None)`. Each call
runs a fresh non-interactive `sh -c` in the working directory.

`output` holds stdout followed by labelled stderr. On failure, check
`diagnostic` and `working_directory`. A non-zero `exit_code` is a command
failure. A signal or timeout leaves `exit_code` null and supplies `signal`
or `timed_out` and `timeout_secs`. Stop and timeout end the process group
and mark the captured output `partial`; a command that cannot answer
within the Stop's moment returns no output. Output that could not all be
collected, as when a process outside the group holds it open, sets
`partial` and `output_incomplete`, the reason. Check for changes before
repeating. A truncated text stream saved at `stdout_artifact_path` or
`stderr_artifact_path` has a `stdout_follow_up` or `stderr_follow_up` call
where an available reader can continue from the end of the shown beginning. A stream that is not plain text — a NUL byte anywhere, or
text `file_read` would refuse — keeps its path without a follow-up. A
stream holding bytes that are not UTF-8, however short, shows them
replaced in `output`, sets `stdout_not_utf8` or `stderr_not_utf8`, and is
saved exactly at its artifact path.
If saving fails, `stdout_artifact_error` or `stderr_artifact_error` says why.

### Workspace tool output

Local gateway sessions store tool artefacts in managed session scratch,
independently of attached workspace write permission:

```
<session scratch directory>/.swage/tool-output/<turn_id>/<call_id>/<record_id>/<filename>
```

`shell` and `python_execute` keep a stream's artefact when the stream was
truncated, or when it holds bytes that are not UTF-8, however short; any other
stream that fits in the result is reported inline with no artefact file.
`browser_act` captures the page after a click, selection or scroll, and not
after typing, unless `screenshots` under `[tools.browser]` is `off`
(`actions`, the default, and `all` do the same). The executor identifies
registered secrets it resolved (`GatewayToolContext::resolved_secret`). A
secret the tool typed is kept for the page's lifetime
(`SiteGate::typed_secrets`, held through `PageSession.sites`), and a capture
is discarded when the browser's own DOM snapshot
(`DOMSnapshot.captureSnapshot`, which page scripts cannot change) holds one,
or the value of any registered secret, in any string, before or after the
capture. The snapshot covers in-process frames and shadow roots, open or
closed; a frame rendered in another process (a cross-site `iframe`, `frame`,
`object`, `embed` or `fencedframe` with no document in it) cannot be searched,
so it discards the capture where a secret was typed on the page
(`snapshot_may_hold`), as does a snapshot that cannot be taken. Every browser
tool writes the full accessibility snapshot as `snapshot.txt`, named by the
result's `full_snapshot`, only when the returned snapshot was elided or cut;
otherwise the snapshot is inline with no full-snapshot artefact, though a
screenshot can still come with it. `url_fetch` keeps every successfully
fetched body whole, whatever its size — `raw-body.html` for HTML,
`raw-body.txt` for other text — and reports the artefact even when the body
fits inline.

The local tool result reports the artefact's full path. `file_read` can open
text artefacts and screenshots directly. A browser action's screenshot is
also its result's `images` entry (see Images in tool results). `<record_id>` is the UUID
of the call's stored record, since calls of one turn can share a call id; work
with no such record (a plugin reply action, a schedule's script) has no such
level.

On first write, the gateway creates `.swage/tool-output/` in session scratch
and writes a `.gitignore` containing `*` into it. Local gateway tool output
does not create files or directories in an attached workspace.

Paired-device execution still stores artefacts in its working directory at
`.swage/tool-output/` and reports relative paths.

### Plugin packages

Plugin tools come from installed plugins (`crates/swage-plugin`, the kernel;
`crates/swage-gateway/src/plugin/`, the install records, enablement and the
`PluginTool` wrapper). A plugin is a package directory with a `plugin.toml`
manifest and either a script or a `[process]`; the manifest declares the tools
it provides, the host grants it needs, the secrets it holds and the function
it is a variant of. Installing (`POST /api/plugins`, Settings → Plugins, or
the `plugin_package` tool, all through `plugin::installation`) uses the next
number after the highest saved revision for the package's name. The gateway
copies the package to a fresh directory under `<data root>/plugins/<name>/`
before recording the revision and registering its tools. If the copy, load or
revision write fails, the gateway tries to remove the attempted copy and never
writes into an existing package. The `plugin_installed` audit event records
both `installed_from` and the `install_dir` the revision runs from. The
install then enables the plugin as the request's `enable` says
(`PluginInstallEnablement`: `install`, the HTTP default; `topic` with
`topic_id`; `unchanged`). A topic that does not exist refuses the request
(`PluginServiceError::TopicNotFound`) before the install. The revision with
its `plugin_installed` event and the requested enablement with its
`plugin_enabled` event commit in one transaction (`install_from`), so a failed
write leaves the earlier revision and enablement in force. A package with any
`provides.provider_wrappers` is installed as `unchanged` whatever `enable`
says: it takes effect only by [placement](#placing-wrappers) and a restart. At
start, `PluginService::install_shipped` installs each shipped package
(provenance `shipped`) whose version has no shipped revision yet, enabled for
the install where the install scope has no saved decision. A package already
installed at its shipped version with no saved install-scope decision is
enabled for the install alone (`enable_shipped`: a `plugin_enabled` event, no
revision, no `plugin_installed`); a saved decision stands. A failure is logged
and the next start tries again.

`POST /api/plugins/package/controls` with
`{source_path, enable?, shown_topic_id?}` previews the reply controls and web
actions a package offers without installing it
(`installation::preview`), and `GET /api/plugins?topic_id=…` adds each one's
`topic_choice` beside its `installation_choice`. Both are sentences from
`control_account::Standings::account`, which follows the selection in
`plugin/function.rs` for each kind. For a web action it says where the plugin
a setting names cannot serve (switched off, not installed, not loading, no
longer offering the control) and that the built-in serves until it can. For a
reply control it says whose button a conversation gets: the declaring
package's own, or among packages that share the location the pinned one, a
draw, or the first by name where experimentation is off there, and that no
button is shown where the one chosen cannot serve. A preview and the tool's
questions give the sentences as they would stand after the change
(`control_account::Prospect`). A preview answers for the topic in
`shown_topic_id`, or else the one `enable` names. The tool's questions answer
for the topic a change is made in, or else under the installation's settings
with the calling conversation's topic beside them.

For `POST /api/plugins`, reuse `source_path`, `enable` and `shown_topic_id`
and pass the entire `PluginControlPreview` as `shown`. Omitting it skips
comparison. The preview includes `name`, `version`, `package_digest`
(SHA-384 over the package tree including helpers and file modes), `grants`,
`provider_wrappers`, `replaced_revision`, effective `enable`,
`enabled_for_install`, `enabled_topics`, `disabled_topics`, `web_actions`,
`reply_controls`, `removed_web_actions` and `removed_reply_controls`.
A reply control’s `shared` distinguishes a shared button from a private one.

The gateway compares the copy and its effects with `shown` before loading
it. On mismatch (409), get a fresh preview and show it before retrying.
For [installation by an agent](#plugins), the approval also accounts for
the agent’s control choices in the conversation’s topic where applicable.

A web action whose chosen plugin cannot serve the session's scope is selected
as `FunctionSelection::StandIn`: the built-in serves, the session's
`variant_selected` record stands, and `web_action::record_service` adds a
`variant_not_served` event when that starts and a `variant_served_again` event
when the plugin is back. A pin that names no candidate records no choice, so
the pin takes hold once the plugin serves. `WebActionModules.plugins` names
the serving plugin only where the session's settings pin it.

`GET /api/plugins` includes plugins with only inactive revisions. For those
plugins, `service.state` is `inactive`, the top-level revision metadata
describes the newest saved revision, and the plugin offers no capabilities.
The gateway returns 409 for revision-specific requests while the plugin is
inactive, including settings, secret bindings and reply control calls. An
install of the same name activates a new revision using the saved enablement
choices.

`DELETE /api/plugins/{name}` (`handlers::plugins::remove_plugin` →
`PluginService::remove`) answers 204; 404 for a name not installed; 422 where
any saved revision's provenance is `shipped`. One storage transaction
(`remove_plugin`, `swage-storage/src/sqlite/plugin.rs`) deactivates the active
revision, marks the newest revision `removed`, deletes the name's rows in
`plugin_enablement`, `plugin_secret_grants` and `plugin_settings`, and writes
a `plugin_removed` audit event (metadata `revision`, `source`: `operator_http`
with no session, or `plugin_package` with the calling session where an agent
removed it; `enablement_changes` (each cleared decision with a null new one),
`prior_state` `{settings, secret_bindings}` as they stood, `new_state`
`{settings: [], secret_bindings: []}`; registered secret values masked,
refreshed first so a file-backed secret's current value is masked). A
`plugin_removed` event release 0.0.2 wrote, kept in a store carried from it,
has no `enablement_changes`: its cleared decisions are
`prior_state.enablement`, beside `new_state.enablement: []`. The gateway then
drops the plugin from the installed set and stops its active and retired
executions: an isolate is stopped, a process plugin's processes with reason
`removed`. Revision history, the package copies under `<data
root>/plugins/<name>/`, the secret inventory and earlier audit events stay. A
name whose newest revision is `removed` is not loaded at start and is absent
from `GET /api/plugins`, unlike one with only inactive revisions. A later
install of the name takes the next revision number with no saved enablement,
settings or bindings, so its request's `enable` alone decides where it serves.
A running isolate tool call or reply control that the removal cuts off fails,
its message carrying `the plugin was removed while this was running, so it was
stopped before it finished; the plugin is no longer installed`
(`call_interruption::REMOVED`).

Enablement (`InstalledPlugin::enabled_for`): a topic's own answer wins;
with none, or with no topic ID, the install's answer applies.
`PUT /api/plugins/{name}/enablement` with `topic_id` sets that topic's
answer (an unknown ID is refused) and with none sets the install's. A
session in the general scope carries the general scope's stored topic ID
(`TopicStore::general_scope`), so an answer set under that ID governs it
and the install's answer governs it otherwise. `GET /api/topics` gives
that ID as `general.id` (`TopicListResponse.general`), apart from
`topics`; a general-scope session carries no `topic_id` on the wire.

A script plugin loads in a V8 isolate during installation. A process plugin
initialises a broker and starts its process on each session's first call. A
scope that does not enable the plugin (`PUT /api/plugins/{name}/enablement`,
per install or topic) has them withheld at the turn. Every `PluginSummary`
the routes and the tool return carries `placements`: the manifest's
`[graph]` declarations in order, each with the `PlacementOutcome` the turn
graph's composition reached for it (`installation::with_placements` pairs
them in order), or none while the plugin is enabled nowhere or does not
load.

`plugin_package` installs, enablements and secret grants are
`CallEffect::Admit`: they can bring in a script, which the turn's sandbox
cannot confine, or let one read a credential, so a session that reviews calls holds them
for approval even in a sandboxed turn. `disable`, `remove` and `revoke_secret`
are `CallEffect::Act`, reviewed like any other change. The `settings` tool's
`save_provider_wrappers` is `Admit` too, since a wrapper runs whether or not
its plugin is enabled. `list` is
`CallEffect::Observe`. Skipping questions leaves `ask_before_changes` in force.
`source_path` resolves through `resolve_context_path`, or
through the root a remembered read answer opens
(`question::remembered_location_root`); any other place is refused with
`InvalidParameters`, naming no more of the filesystem than the request did.
The tool raises no `RequiresLocationApproval`. Granting access after
approval would let the install read a package the person never saw.

An install question covers the package at `source_path` and what installing
it would change. The same inspection supplies the note and the identity
checked at execution (`VersionReview`). If the copy to install or its effects
differ from what was approved, tell the person nothing was installed. Make a
new `install` call so the person can review and approve what would happen now.
A provider wrapper package leaves enablement unchanged whatever the requested
`scope`. Its wrapper takes effect only after [placement](#placing-wrappers)
of that revision and a gateway restart.

The note for an install or enablement gives the plugin's name, version,
profile, grants, tools, hooks, placements, browser controls and reply controls
offered and what serves each once the change is made, secrets and scope of
any enablement. For `enable`, `Tool::approval_note` reads the installed plugin
without composing the turn graph. For `disable` and `remove`, the note names
the plugin, what stops or is cleared and what serves each control afterwards.
A grant names the plugin and the secret. A revocation has no note. Each control is
accounted for in the topic a change is made in, or else under the
installation's settings with the calling conversation's topic beside them.
`ToolDispatcher::approval_prompt` builds that question for the agent loop and
the nested tool runtime alike, through the execution strategy, so a gateway
tool's note reads `AppState`. The script's `swage.callTool` runs through the
turn's own dispatcher as a nested call, so a plugin's effects meet the same
permission, approval and audit gates as the model's. A package whose tool
takes a built-in tool's name (`PROTECTED_NAMES`, or any tool the dispatcher
registers as built in) is refused at install, the refusal naming the tool. So
is one whose tool has the name of another plugin's active tool, unless both
list `tools.<name>` in `variant_of`, and one holding a symbolic link at any
depth (`PackageError::SymbolicLink`).

### Plugin manifest and host API

`plugin.toml` (`swage_plugin::PluginManifest`, unknown fields refused): `name`
(`[a-z0-9-]+`), `version`, `description`, exactly one of `script` or
`[process]`, `grants`, `secrets`, `variant_of`, `[limits]`, `[provides]` and
`[graph]` (the steps and hooks it places in the turn graph; see the turn
graph's placement rules). Provider and wrapper names match `[a-z0-9-]+` too;
tool, slot, hook point, reply control and web action names match
`[a-z][a-z0-9_]*`. `[limits]`: `heap_mib` (default 64, at least 4) and
`continuous_execution_secs` (default 5); an isolate crossing one is
terminated, recorded as `plugin_terminated` (metadata `serving`, `reason`; a
reply control's also `control` and `invocation_id`, with `serving` = `reply
control {control}`; a provider adapter's `provider` and `step`; a wrapper's
`provider_wrapper`, `step`, `call_id` and `turn_id`), and restarts on its next
call. One isolate per installed plugin serves every session, one invocation at
a time. Globals last between invocations and across sessions; the script
reloads after an uncaught throw, a stop, a crossed limit or an invocation that
was handed a secret. `[process]`: `command` (relative to the package), `args`,
`idle_secs` (default 300); a process plugin provides tools only. In the
sandbox or its fallback only the parent directory of `command` is readable,
not the rest of the package. Its standard input and output go to null. Each
`[[secrets]]` entry is `name` and `description`; a script reads a granted one
with `await swage.readSecret(name)`. The gateway tells a process why it stops
(`PluginProcessStopReason`): `session_closed`, `idle`, `gateway_stopping`,
`superseded` (a newer revision installed), `removed` (the plugin removed) or
`boundary_changed`. A serving process whose boundary differs from the turn's
is stopped as a turn of its session starts and again at each tool call, which
starts one under the call's boundary (`ProcessPlugin::hold_to`).
`plugin::process::limits_changed` stops it without waiting for a turn when the
sandbox, its network, sockets or hosts change in a saved or hand-edited
configuration, and when the session's preset is switched, a remembered
location or leave to run without the sandbox is forgotten, or a workspace
attachment changes. A turn that may not run, because its sandbox cannot start,
stops its session's processes too. If the session is in a turn, its process
goes at the first idle sweep after the turn ends (`stop_outdated`). Under
`sandbox.network = "proxy"` its connections end with the turn that last called
it (`ProcessLauncher::egress`).

Host grants (`HostGrant`) and the functions they add to `swage`; a function
whose grant is absent is not defined:

| Grant | Function |
|---|---|
| `tools` | `swage.callTool(name, arguments)`; a name any plugin provides is refused with `HostCapabilityError` (`GatewayPluginHost::call_tool`), from a tool handler and a reply control alike |
| `model` | `swage.complete({ messages, model?, max_tokens?, temperature? })`, recorded as `plugin_completion` |
| `context` | `swage.context(request)` |
| `run_turn` | `swage.runTurn({ message, instructions? })`: one agent turn in the session the plugin's slot was invoked for, as that session's agent, recorded as the session's own. A manifest with this grant and no slot is refused; only the memory curator's host serves it, any other answering `HostCapabilityError` "this host runs no turns" |

Slot and hook hosts refuse `swage.callTool` with `HostCapabilityError` even
when the plugin has the `tools` grant.

`swage.complete` takes a catalogue key or unique alias in `model`. The gateway
uses the named entry's provider, credential and upstream model ID. An unknown
or ambiguous name is refused before any request is sent. Entries of a provider
that runs an installed program (Codex, Antigravity, Claude subscription) have
no completion adapter. Omitting `model` uses the model and provider serving
the conversation. The succession slot receives the catalogue key in its
request's `model` field. A completion's reply reports the provider-facing
model ID, and its `plugin_completion` audit event records the resolved
`model_key` and `provider_id`. No other provider answers in place of the one a
request names; a refusal is recorded as a `completion` event, and each
`completion` event names the model that served.

A person's Stop withdraws the turn's own model calls and those its steps and
hooks make through `swage.complete`, which are recorded as interrupted. A
`turn_end` hook's calls are not withdrawn.

`swage.model()` needs no grant: `PluginHost::model` answers a `SessionModel {
model, accepts_supplied_reasoning, drops_earlier_reasoning, reads_images,
supports_tools }` for the model the conversation selects. Like every host
call, it is refused once the invocation has read a secret. It answers in a
slot, step or hook using the turn's captured configuration, including a
context-program body (`CompositionHost` forwards to its slot host), and in a
reply control or plugin tool (the conversation's
`ResolvedConfig::session_model()`; a tool called with no conversation config
refuses with `HostUnavailableError`). Provider-adapter hosts
(`SecretOnlyHost`) and the memory curator's slot body (`CuratorHost`) refuse
with `HostCapabilityError`. `TextRole` (`system`, `user`, `assistant`) types
the text form of `StepMessage` and `swage.complete` messages;
`plugin-isolate.json` carries `StepMessage`, `SessionModel`,
`ContextProgramInput` and `ContextProgramOutput`, whose `rendered_messages`
and `messages` are typed as `StepMessage` and read one at a time through
`swage_core::step_message_value`.

Always present: `swage.log(message)`, `swage.progress(message)`,
`swage.model()` and the registration functions. `swage.log` outside an
invocation throws `HostUnavailableError`, so one at the script's top level
fails the load. `progress` says what the tool call being served has done so far
(`PluginHost::progress`, `CallProgress::report`); outside a tool's handler it
throws `HostCapabilityError`. See [Call progress](#call-progress). Every declared item needs its
handler, or loading fails naming it:

| Manifest `[[provides.*]]` | Script registration |
|---|---|
| `tools` (`name`, `description`, `parameters`, optional `action_argument`) | `swage.provide.tool(name, handler)` |
| `providers` (`name`, `models_path`, `completion_path`) | `swage.provide.provider(name, { models, request, reply })` |
| `provider_wrappers` (`name`) | `swage.provide.providerWrapper(name, { request, reply })`, `reply` optional |
| `slots` (`name`) | `swage.provide.slot(name, handler)` |
| `hooks` (`point`, `mode`: `observe`, `rewrite` or `veto`) | `swage.provide.hook(point, handler)` |
| `reply_controls` (`name`, `label`, optional `text_label`) | `swage.provide.replyControl(name, handler)` |
| `web_actions` (a table `[provides.web_actions]`: `copy_message`, `download_transcript`), each a standard-base64 WebAssembly module and listed as `web_actions.<name>` in `variant_of` | None. The module has no imports and exports `memory`, `alloc(length: i32) -> i32` and `run(address: i32, length: i32) -> i64` (output address in the high 32 bits, length in the low). `copy_message` takes and returns UTF-8 text; `download_transcript` takes JSON (`format`, `title`, `entries` of `author` and `passages`) and returns the file's bytes |
| `settings_sections` (`name`, `label`, `fields.<key>` with `label` and `default`) | none |

Every handler is called with an input and a context, and may be `async`. The
context is `{sessionId, agentId, callId, workingDirectory, settings}`, `callId`
a string or null. It also has `conversationPosition` in a conversation, and
`replyRequest` (`{plugin, control, reply, text, data}`) in a hook, slot or step
of a fresh reply that this plugin's own control asked for. Provider adapters and
wrappers get `{settings}` alone. `settings[section][field]` holds the plugin's
settings.

| Handler | Input | Returns |
|---|---|---|
| Tool | The model's arguments | Any JSON, the tool's result; an object may carry `images` ([Images in tool results](#images-in-tool-results)) |
| Provider `models`, `request`, `reply` | The listing document; a `ProviderInput`; the endpoint's JSON answer | `DiscoveredModel` list; the body to post; a `ProviderReply` ([Plugin model provider adapters](#plugin-model-provider-adapters)) |
| Provider wrapper `request`, `reply` | The call; one part of its reply | A decision ([Wrapper handlers](#wrapper-handlers)) |
| Slot or added step | The slot's input ([Turn graph](#turn-graph)) | The slot's output |
| Hook at `message_inbound` | `{content}` | A hook answer |
| Hook at `tool_call` | `{name, arguments}`, registered secrets masked | A hook answer |
| Hook at `turn_start` | `{sessionId, turnId}` | Nothing: it observes |
| Hook at `turn_end` | `{sessionId, turnId, state}`, `state` one of `completed`, `refused`, `incomplete`, `failed`, `cancelled`, `interrupted` | Nothing: it observes |
| Reply control | `{message_id, content, text}`, `text` null where none was given | `{message, fresh_reply?}`; `fresh_reply` is `{data, on_step_failure?}` |

| Hook answer | Mode it needs | Effect |
|---|---|---|
| `{ action: "continue" }`, or nothing | any | The event goes on as it was |
| `{ action: "rewrite", event }` | `rewrite` or `veto` | `event`, in the shape handed over, goes on in its place |
| `{ action: "veto", reason }` | `veto` | The message or call is refused with `reason` |

Any other answer is not used and is recorded as `plugin_hook_answer_unused`.

`action_argument` names the argument that says what a call does, so a person is
asked about each action apart. `parameters` must require that argument and list
its values in an `enum`, or the manifest is refused.

A whole package, `plugin.toml` then `plugin.js`:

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

```js
swage.provide.tool("echo", async (params, context) => {
  swage.log(`echoing for session ${context.sessionId}`);
  return { echoed: params.text };
});
```

The top-level `variant_of` array lists the shared function locations this
revision implements. Omit it for a package with no shared functions. Each
location names something the package provides, once. Variants of a tool must
declare the same `description`, `parameters` and `action_argument`, and
variants of a reply control the same label and text input. The location names
are `tools.<name>`, `providers.<name>`, `reply_controls.<name>`,
`web_actions.<name>`, `slot.<slot>`, `hooks.<point>.<function>` and
`provider_wrappers.<name>`. A session chooses independently at each location.

### Call progress

Any tool reports through `ToolContext::call_progress()`; the latest report
stands. While the call runs, `CallProgress::each_report` hands each to
`race_tool_dispatch` (`swage-agent`) or `NestedToolRuntime`, at most one each
500 ms (`REPORT_INTERVAL`), which mask and scan it and send a `tool_progress`
frame. A replayed turn sends the latest for each running call. A call cut
short, by a Stop, a shutdown or its own question timing out, is settled with it
and with those of the calls it ran that had not finished (`cut_short_result`,
`CallProgress::cut_short_account`). A plugin's message is trimmed,
masked and scanned whole, and then cut at 300 characters
(`MAX_PROGRESS_CHARS`); an empty one is ignored. Reports are not stored otherwise.

### Plugin process messages

The process connects to the Unix socket in `SWAGE_PLUGIN_SOCKET`. Each side
sends one JSON object per line (16 MiB at most), tagged by `kind`
(`swage_protocol::plugin::PluginProcessMessage`, `PluginProcessRequest`;
schema `crates/swage-protocol/schema/plugin-process.json` in the source
repository). It has 30 seconds from its start to connect, then another 30 to
send `ready`.

| Process sends | Fields |
|---|---|
| `ready` | `tools`: string array; first message. A declared tool missing from it fails the start |
| `result` | `id` of the invoke, `value`: any JSON; an object may carry `images` ([Images in tool results](#images-in-tool-results)) |
| `failure` | `id` of the invoke, `name`, `message` |
| `call` | `id` of its own, `invocation` (the invoke's `id`), `name`, `payload`. `callTool` takes `{name, arguments}`; `log` and `progress` take a string |

| Gateway sends | Fields |
|---|---|
| `invoke` | `id`, `tool`, `params`, `context`: `{sessionId, agentId, callId (string or null), workingDirectory, conversationPosition?}`; see [Plugin conversation position](#plugin-conversation-position) |
| `reply` | `id` of the call, `reply`: `{ok: true, value}` (`value` absent where it is null) or `{ok: false, error: {name, message}}` |
| `stop` | `reason` (`PluginProcessStopReason`); signalled after 5 seconds, killed 1 second later |

Invokes overlap: answer each by its `id`. A line the process does not take
within 10 seconds (`WRITE_TIMEOUT`) fails: an `invoke` so refused fails its call
and the next call starts a new process; a `reply` so refused fails only the
invocation that asked.

| `call` `name` | `payload` | Grant |
|---|---|---|
| `callTool` | `{name, arguments}` | `tools` |
| `complete` | as `swage.complete` | `model` |
| `context` | as `swage.context` | `context` |
| `model` | `null`, present: a `call` without `payload` ends the process | none |
| `log` | string | none |
| `progress` | string: how far the tool call has got; the last one sent stands | none |

Any other name, or one without its grant, answers `HostCapabilityError`. A
`call` whose invocation has ended answers `HostUnavailableError`. `readSecret`
is a script's alone.

### Plugin model provider adapters

A provider entry with `protocol = "plugin"` names its adapter as `adapter =
"<plugin>/<provider>"`, or `adapter = "providers.<name>"` where the package
lists that location in `variant_of`, and needs `base_url`; validation refuses
an entry that lacks either (`providers.entries.<id>.adapter`, `.base_url`).
Settings offers the `Plugin adapter` kind only while an installed plugin
declares a provider. `swage_provider::TranslatedProvider` owns transport: it
posts the body `request` returns to `<base_url>/<completion_path>` with
`Authorization: Bearer <key>` when the entry has a key, reads one JSON answer,
and passes it to `reply`; model discovery GETs `<base_url>/<models_path>` and
passes the document to `models` (`plugin::provider::discover_models`). Shapes:
the `plugin-provider` schema (`swage_protocol::plugin::provider`:
`ProviderInput`, `ProviderReply`, `ProviderOutput`
`text`/`reasoning`/`tool_call`); `models` returns `DiscoveredModel` (`id` with
a flattened `ListedCapabilities`), held to `ListedCapabilities::validated` as
a listing Swage reads itself is. Example:
`crates/swage-plugin/examples/catalogue-provider/`.

`PluginEndpointTranslator` resolves the adapter at every round, for the topic
of the session the round serves (`provider_adapter`); a plugin not installed,
serving and enabled there fails the round with `InvalidConfig` and sends
nothing. A translation that throws is a `ProviderAnomaly`. Where an agent set
the provider's address, `swage.readSecret` in the adapter fails with
`HostCapabilityError` until the person chooses **Trust this address** in
Settings. A completion a plugin requests through `swage.complete` cannot be
served by that plugin's own adapter and is refused.

### Plugin provider call wrappers

A wrapper stands around every HTTP request the gateway sends to a provider: turn
rounds, summaries, `swage.complete`, voice and every model listing, each retry
included. Turns in an installed program (Codex, Antigravity, Claude Code) pass
none. It sees the request before it leaves and may stop or change it, and may do
the same to the reply before the gateway reads it.

A package with a wrapper holds no grants, provides nothing else (tools,
providers, slots, hooks, web actions or reply controls), and declares no
settings section that varies by model. The transport is
`swage-provider/src/call_wrapper.rs`, the gateway's side
`swage-gateway/src/plugin/provider_wrapper.rs`, and the shapes are
`swage_protocol::plugin::provider_call` (schema `plugin-provider-call`).

#### Wrapper handlers

`swage.provide.providerWrapper(name, { request, reply })`, `reply` optional.
Bytes are `{ text }` where they are UTF-8 and `{ base64 }` otherwise; answer in
either form.

The `request` handler receives:

| Field | Holds |
|---|---|
| `call_id` | Names the call; every part of its reply carries the same one |
| `purpose` | `listing`, `count_tokens`, `round` or `speech` |
| `provider` | The provider's configured id |
| `method`, `url` | The method, and the endpoint's origin alone, ending in `/`. Neither can be changed |
| `headers` | By lower-case name, a repeated header's values joined with `, `. Credential headers are left out |
| `body` | The body's bytes, credential values masked |
| `session_id`, `turn_id` | What the call serves, where it serves one |
| `connection` | The peer the request will reach: see [The connection](#the-connection-a-wrapper-is-shown) |
| `evidence` | By declared name: see [Evidence sources](#evidence-sources) |

| `request` answers | Effect |
|---|---|
| `{ action: "continue" }` | Passed on as built |
| `{ action: "rewrite", body?, headers? }` | `body` replaces the body; each of `headers` is set. Omit `body` to change headers only |
| `{ action: "veto", reason }` | Nothing is sent; the turn fails with `reason`, after who gave it |

The `reply` handler receives `{ call_id, part }`:

| `part.kind` | Fields | When |
|---|---|---|
| `head` | `status`, `headers` | Once, first |
| `body` | `bytes` | For each part of the body as it arrives |
| `end` | none | The reply was read to its end |
| `unfinished` | none | The call ended any other way: also for a wrapper that vetoed in `request`, or at `head` or `body`, so accept it for a `call_id` with no state. One that vetoed at `end` does not get it. The answer is not read |

| `reply` answers | Effect |
|---|---|
| `{ action: "continue" }` | The original part is passed on |
| `{ action: "rewrite", bytes }` | `bytes` stand in the part's place; empty bytes pass nothing on, and the gateway does not keep the part: keep what you mean to pass on later |
| `{ action: "veto", reason }` | No more is read and the call fails with `reason`, after who gave it |

- A request passes the wrappers in placement order and its reply in reverse.
- Parts of several calls may interleave. Keep state under `call_id` and drop it
  at `end` or `unfinished`.
- A reply part runs only in the program that decided the call's request. An
  isolate that has started afresh since (a handler threw, met a limit or read a
  secret) stops the call. So a wrapper that reads a secret in `request` cannot
  also read that call's reply.
- Nothing is delivered to a program that has ended or once the gateway is
  shutting down.

#### What a wrapper may not see or change

| Kind | Headers |
|---|---|
| Credential: withheld, and refused in a rewrite | `authorization`, `proxy-authorization`, `cookie`, `set-cookie`, `x-api-key`, `x-goog-api-key`, `api-key` |
| Routing, connection, framing: refused in a rewrite | `host`, `forwarded`, `x-forwarded-*`, `connection`, `proxy-connection`, `content-length`, `transfer-encoding`, `upgrade`, `te`, `trailer`, `expect`, `x-original-url`, `x-original-host`, `x-rewrite-url`, `x-http-method-override` |

A header whose original value is sensitive or masked is refused in a rewrite too.

- **Masked** in headers, bodies and reply parts, across network chunks and JSON
  escapes: the provider's key; the user and password in its address; each query
  value of the configured address; and each path segment of it that does not read
  as words (letters joined by `-`, `_` or `.`, none longer than 15). In the reply,
  every secret the gateway delivered to a `request` handler is masked as well.
- A value shorter than 8 bytes is withheld as its header alone and not searched
  for.
- Returning the visible bytes unchanged passes the original. Changing a masked
  body or reply part stops the call.
- A body rewrite cannot carry a secret delivered to the invocation: as `{
  base64 }` it stops the call, and as `{ text }` it goes on with
  `[REDACTED_SECRET]` in the secret's place. A secret may go in a writable
  header, which later wrappers and the record see masked.
- `swage.readSecret` is refused (`HostCapabilityError`) for a provider whose
  address an agent set and the person has not trusted; uncaught, that stops
  the call.

#### The connection a wrapper is shown

The connection is opened before any wrapper is asked, within 30 seconds. An
endpoint that cannot be reached, or whose peer fails verification, fails the
attempt with no wrapper asked. `connection` holds:

| Field | Holds |
|---|---|
| `address` | IP address and port reached, as `203.0.113.7:443` or `[2001:db8::7]:443` |
| `tls` | `null` over plain `http`; otherwise the fields below |
| `tls.version` | `"1.3"`, `"1.2"`, `"1.1"` or `"1.0"` |
| `tls.group`, `tls.cipher_suite` | IANA names, as `X25519MLKEM768`, `TLS_AES_256_GCM_SHA384`; `group` is `null` for an RSA key exchange or a finite field of the server's own |
| `tls.certificates` | The peer's chain, its own first, each standard padded base64 of the DER |
| `tls.public_key_sha384` | SHA-384 of the peer certificate's DER SubjectPublicKeyInfo, lower-case hex |
| `tls.exporter` | RFC 9266 `tls-exporter` (label `EXPORTER-Channel-Binding`, empty context, 32 bytes), lower-case hex; `null` before TLS 1.3 |

The peer is verified against the machine's certificate store for the endpoint's
host, with resumption off. The request leaves on that connection or not at all,
over HTTP/1.1, with no redirect followed (a redirect comes back as the reply) and
no proxy from the environment (`HTTPS_PROXY` and the rest). A read waits at most
300 seconds for the next bytes. No connection is reused: a retry opens its own
and asks the wrappers again.

#### Evidence sources

```toml
[[provides.provider_wrappers.evidence]]
name = "report"                    # lower-case identifier; the key in `evidence`
path = "/v1/attestation/report"    # begins with one `/`; may carry a query
max_age_seconds = 0                # 0 or omitted: read afresh for every call
```

Before the `request` handler is entered, the gateway sends a `GET` of each `path`
on the call's own connection, with no credential and none of the request's
headers. `evidence.<name>` is `{ path, status, headers, body, age_seconds }`,
whatever the status; `age_seconds` counts whole seconds before the handler was
entered.

- With `max_age_seconds` above zero an answer is kept that long for later
  calls to the same endpoint origin and peer: the same `public_key_sha384`
  over TLS, the same `address` without it.
- A kept answer that reaches its limit while the call's other sources are read is
  read again once, so `age_seconds` can exceed `max_age_seconds` where the reads,
  or waiting for the wrapper, take longer.
- A read over 10 seconds, an answer over 1 MiB, or a read that cannot be recorded
  stops the call.

#### What stops a wrapped call

A stopped call is not retried, not failed over and not counted by the circuit
breaker (`ProviderError::CallStopped`). The turn fails with the reason as its
failure message. It stops on:

- a `veto`;
- a handler that throws, meets a limit or answers no decision (the script's own
  error goes to the gateway's log only);
- a placement that cannot be met: the plugin is not installed, did not load,
  serves another revision or does not declare the wrapper (enablement is ignored);
  or a variant that cannot be chosen;
- a rewrite that sets a protected header, changes masked bytes, or cannot be
  used (a header HTTP cannot carry, invalid `base64`);
- an evidence read that fails;
- a record that cannot be written before the request leaves, or before a
  rewritten reply part is passed on.

Once a stream's provider has given its last word, the gateway reads on so that
every `reply` handler sees the whole reply: up to 10 seconds after a finished
reply and 2 seconds after a failed one, with up to 2 seconds more for a part a
wrapper is already deciding. Only a wrapper's stop in that time changes the
outcome.

#### Placing wrappers

`provider-calls.toml` in the data root places them, in order: `[[wrappers]]` of
`plugin`, `wrapper` and `revision`. Declaring a wrapper places nothing.
Serialise edits with Settings saves. On filesystems supporting `flock`,
`swage-config/src/provider_calls.rs` locks the open file. An in-place
edit between the final check and the write can still be overwritten.
After a failed save, read the file before restarting.

- Placed revisions that list one `provider_wrappers.<name>` in `variant_of` form a
  variant group at its first entry.
- The gateway reads the file when it starts. It must be a regular file with one
  name, or the start fails; a missing one is created empty. A placement that
  differs from the last recorded one is recorded as a `configuration_change` under
  `provider_call_placement`.
- `GET` and `PUT` on `/api/settings/provider-wrappers` read and replace the
  saved list for **Settings → Providers** and the `settings` tool. Both return
  `saved` in request order, `offered` (the revisions available to add or
  switch to) and `restart_required`, true while the saved list differs from
  the one in force (false does not say that the file can be read: see
  `problem`). `GET /api/settings` and `GET /api/settings/restart-required`
  report the same restart status.
- Each `saved` entry includes its `evidence` sources and a `problem` if it cannot
  run. Such a wrapper blocks provider calls while in force. A save refuses to add
  one but allows it to stay. Leave it in place unless the person chooses to
  change its revision or remove it.
- Changing the list or replacing an unreadable file sends `settings_changed`
  and records a `configuration_change` under `provider_call_placement`
  (action `save_provider_wrappers`, against the calling session for the tool).
  Saving the same list again does neither.
- `GET /api/plugins` carries `provider_calls`: the file's path and each placed
  wrapper with its `problem` and `evidence` sources.
- No file tool writes the file, under any grant or by another name. A sandbox
  that is granted the data root mounts it read-only, from the file the gateway
  opened at its start, and is refused where that file has since gained a
  second name (a hard link).

#### Saving wrappers with the `settings` tool

Call `get_provider_wrappers` first. The page and the tool both send two arrays
in the body of `save_provider_wrappers`. The tool requires `replaces` even
though the general HTTP API makes it optional and `explain` may show it as
such. Each entry in either array has only `plugin`, `wrapper` and `revision`.

- `replaces` holds every entry from `saved` in the original order, including
  any that cannot run. For a valid empty list send `replaces: []` and omit
  `replace_unreadable`.
- `wrappers` holds the complete list in the order requests should pass through
  it. Keep unchanged entries, take new revisions from `offered` and list each
  plugin's wrapper at most once. An empty array removes all wrappers.

With a top-level `problem`, `saved: []` means the file could not be read as a
list. It may contain wrappers. If Swage could read the bytes, it returns an
opaque string identifying them in `unreadable_revision`. Without that string
the API cannot replace the file. Explain the problem and that saving would
overwrite the file named in `file`. Only if the person chooses to replace it,
copy that reading's `unreadable_revision` into `replace_unreadable` alongside
`replaces: []` and the complete `wrappers` array.

A conflict (HTTP 409) can mean the file changed, became unreadable or was
locked. An edit or repair also invalidates a request to replace an unreadable
file. If Swage cannot confirm the write it returns
`save_unconfirmed` (409), sends `settings_changed` and attempts to record
`configuration_change_attempt` with `outcome: "uncertain"`. Tell the person the save could
not be confirmed.

After a conflict or repair, call `get_provider_wrappers` again. For a readable
file, compare the requested change with the fresh list, including revisions
and order. If the change is already present, report what the file holds
without saving again. Otherwise use the fresh `saved` for `replaces` and
build `wrappers` from it with only the changes still needed. Preserve other
edits and ask the person which to keep if they conflict. A decision to
replace an unreadable file covers only the bytes that reading identified.

Check `restart_required` after saving. The gateway keeps using the wrappers
in force until it restarts. Restart only with the person's agreement, since
every running turn ends.

#### Records of a wrapped call

Except for `provider_call_leaving` and `provider_call_reply_compared`,
events are filed against the plugin with
`call_id`, `wrapper`, `revision`, `provider`, `url`, `turn_id` and the
session, in order. Registered secrets are masked in recorded headers and
bytes, in base64 and across reply parts too.

| Event | Says |
|---|---|
| `provider_evidence_read` | One read: source, path, peer address and key digest, status, size, SHA-384 of the body. A kept answer handed on is not recorded again. Filed under no session where `max_age_seconds` is above zero |
| `provider_call_admitted` | A request let go unchanged |
| `provider_call_rewrite_proposed` | A request rewrite as it was answered |
| `provider_call_rewritten` | A rewrite that was accepted: `body` as passed on (null where it was not replaced) and the `headers` set, and `change`, the parts that differ `before` and `after` |
| `provider_call_leaving` | For a turn's attempt, the masked request ready to be sent: `call_id`, `body`, `body_bytes` and `headers`, filed under the `provider_attempt` by its id. Neither the bytes on the wire nor a sign that they were sent |
| `provider_call_reply_compared` | Filed under `provider_call` by `call_id` when any wrapper rewrote the reply. `turn_id`, `attempt_id`, `stopped` and `changes` in reader order, with `null` for an unchanged reply at that reader |
| `provider_call_reply_rewritten` | `parts`, each `part` and `passed`, with `handed` for a `body` part, committed before the adapter reads the changed bytes. One event for each part of the reply as it arrives |
| `provider_call_reply_rewrite_proposed` | The same, for a reply rewrite that never reached the adapter |
| `provider_call_stopped` | A stop: `stopped_at` (`request` or `reply`) and `reason`. A refused rewrite is filed against the wrapper that made the refused change |
| `provider_call_abandoned` | The call ended with nothing else saying how: `stopped_at` (`request`, `dispatch` or `reply`), and cause `transport_failure` or `released`, for each wrapper the call reached |

- Records made at `request`, the admitted, rewritten and proposed ones
  included, hold `connection`; those of a reply's rewrite do not. A stop made
  before any handler ran holds it too, so it does not show that a wrapper saw
  the request.
- Where all declared evidence was gathered they also hold `evidence`: each
  source's `read_event`, `read_at`, `sha384` and `kept`.
- **Whether the request was sent.** An attempt's outcome is `not_sent` where the
  request never left: vetoed, withdrawn first, refused a connection, or stopped
  while one was being made. A Stop once it may have left records `interrupted`,
  whether or not it reached the endpoint; `stopped_at` says how far the call got.

### Plugin conversation position

`PluginCallContext.conversation_position` projects to
`context.conversationPosition` for script handlers and process tool invocations.
The turn coordinator and delegated turn assembler capture it from the
selected thread before invoking plugins. The position travels with the graph
context and the bound tool registry. Provider translations and curation
calls omit it.

`priorAssistantReplies` counts stored assistant reply rows in replay history
on the retained prefix. `priorCompactedTurns` counts the distinct earlier
turns represented in that history whose context snapshots record removal
of history messages. The storage transaction that writes the snapshot
keeps the compaction fact with its turn. Branch creation carries it with
every retained turn record, whether or not the turn's reply survives the
cut. Edits, Ask again and `fresh_reply` count from the new branch's prefix.
Retry on a failed turn resends on the same thread, so the failed turn's
stored partial reply counts. A reply control reads the prefix before its
target reply's turn, or before the reply for a row with no turn. Its own
`swage.callTool` cannot name a plugin tool, but a plugin tool reached
through a tool it calls, such as a `python_execute` program's nested call,
sees the same position.

The trail records the served counts in `conversation_position_recorded`
for turns and `plugin_reply_control_started` for reply controls. The turn
event is a reconstructive record: if it cannot be written, the turn
records a `turn_record_degraded` gap naming `conversation_position` and
goes on serving the position. If that gap cannot be written either, the
turn fails, and its failure names the lost position record.

### Reply controls and plugin settings

| Route | Body | Errors |
|---|---|---|
| `GET /api/plugins/{name}/settings/{section}` | Optional `?key=<catalogue-key>` → `PluginSettingsSectionValues` (`revision`, `values`, `overridden` for a key) | 404 unknown plugin, 422 unknown section or invalid target |
| `PUT /api/plugins/{name}/settings/{section}` | Same query. `SavePluginSettingsSection` (`revision`, `values`, optional `baseline` and `store_as_sent`) → `PluginSettingsSectionValues` | 409 stale plugin revision, removed override or stale reset, 422 invalid target or values, or a value holding a registered secret (`GET` too) |
| `GET /api/conversations/{id}/reply-controls` | → `ReplyControlOffers`: `controls`, each `function`, `binding`, `control` | 404 conversation |
| `POST /api/conversations/{id}/messages/{message_id}/reply-controls/{control_id}` | `InvokeOfferedReplyControlRequest` (`binding`, optional `text`); `control_id` is the URL-encoded `function` → `ReplyControlOutcome` | As below; 409 stale `binding` |
| `POST /api/conversations/{id}/messages/{message_id}/reply-controls/{plugin}/{control}` | `InvokeReplyControlRequest` (`revision`, `text`) → `ReplyControlOutcome` (`message`, `started_reply`: `branch`, `turn_id`) | 404 conversation, message or plugin; 422 refused (not an assistant reply, text sent to a control without `text_label`, not enabled, shared through `variant_of`, or the conversation's own model unavailable to a handler that needs it); 409 revision no longer serving; 500 `runtime_error` if the handler failed, was interrupted, or finished and the fresh reply it requested was refused |

A setting's type follows its `default` (`PluginSettingValue`: text,
boolean, `i32`). A section without `varies_by` has one shared value per
field. A section with `varies_by = "model"` has defaults and can override
them by exact key from the installation's model catalogue. An omitted
`key` addresses the defaults. The HTTP handlers and `plugin_settings`
tool share the same validation and save path. The tool's `list` names each
section's dimension when declared and returns the offered model keys
(`models.entries`) in `keys.model`. A switched-off model's key is refused
as unknown by both while it is off (`plugin/settings.rs`, `target`); its
override is kept.

For `plugin_settings`' `save` or an HTTP `PUT`, use the same plugin, section
and optional key as the read. Copy the whole read result into `baseline`
(`revision`, `values` and, for a key, `overridden`, even when false). Send
`revision` again alongside `baseline`.

- To edit, send only changed fields in `values`. Omitted fields and those
  equal to the baseline keep their latest values. Without `baseline`, an
  object replaces the section and must contain every declared field.
- An HTTP `PUT` can name fields of `values` in `store_as_sent`. Each is
  stored even where it equals the baseline. The Settings form names each
  field it sends at the value it first read there, because a save of its
  own that got no answer, or another editor, may have changed the field
  since that reading (`stores/plugin-settings-edit.ts`).
  The tool takes no such argument.
- To clear a model override (**Use default**), send `values: null` with the
  original baseline. Keep that reading with the draft across
  refreshes so a reset cannot discard an edit the person never saw.

A different serving plugin revision invalidates the save. With a baseline,
Swage also refuses to recreate an override removed since the read or to
reset a section whose values or override status have changed. Read again,
preserve other edits and ask the person about any conflict before retrying
with the new reading.

A text field's `selector` names the `SettingsCatalogue` its value is chosen
from (see [What Settings offers as
choices](#what-settings-offers-as-choices)) and requires `default = ""`
(`swage-plugin/src/manifest.rs`). To change the selection, send a value the
catalogue offers now, or the empty string for nothing chosen. For
`completion_model` that is an offered catalogue key for a provider that
supports plugin completions, and the empty string is the conversation model:
the plugin omits `model` when calling `swage.complete`. The tool lists the
selector by field in `selectors` and each used catalogue's values in `keys`
under the catalogue's name, such as `keys.completion_model`. If a saved value
stops being offered, reads still return it. A save may keep that field's
current value when editing other fields (`plugin/settings.rs`,
`validate_settings`). Once replaced or cleared, the value must be offered
again before it can be selected.

SQLite keys settings by plugin, section, dimension and catalogue key. Saving
an object pins the complete resulting section, including fields inherited
after a plugin upgrade. A change to what is stored commits together with its
`configuration_change` event, even if the effective values stay the same.
The event's states say of each field whether it followed a default or was
fixed in place by a save (`value_is`), so a field the save fixed is among
the event's `changes` and named in its summary though its value is the same.
An identical repeat writes neither. The tool records the change against the
calling session. The audit entity is `plugin_settings`
`{name}/{section}` for defaults or `{name}/{section}/{dimension}/{key}` for an
override. Catalogue saves and startup discard the overrides of keys outside
`ModelCatalogConfig::keys_with_settings`: every row, switched off included,
and every model a saved listing has named. Each discard has an audit event. A
model re-added under the same key starts on the section defaults.

`PluginRuntime` reads `context.settings[section][field]` as the isolate takes
the call up, so a save made while it waits is seen. It resolves each field
using the first compatible value from the override, saved section default and
manifest default. Model overrides use the same catalogue key as the invocation
host's `swage.model()` answer, including the selected key of a delegated turn.
A host without a single catalogue model uses the section defaults. A provider
adapter's `request` and `reply` use the catalogue key of the route the
provider was built for: `PluginEndpointTranslator` binds it to each round and
passes both translations one `AdapterRound`. Its `models` call, made while an
endpoint is listed, selects no model and uses the section defaults
(`runtime/settings.rs`, `SettingsModel`).

`plugin::reply_control::invoke` runs the handler on a spawned task, so a
dropped request does not end it. The handler receives `{ message_id, content, text }` (the stored reply's id and content, and the submitted text)
and the context. `swage.callTool` runs on the reply's session with its
registry, grants, deny list, sandbox and location checks; a call needing
approval or reaching an ungranted location asks in the conversation as the
action's question (`approval_required` names `reply_action` with
`invocation_id` and `message_id`), answered through the ordinary decision
routes and remembered scopes.

A handler returns `ReplyControlResult` (`message`, optional `fresh_reply`
with `data` and `on_step_failure`). With `fresh_reply`, once the handler has finished,
`plugin/reply_control/fresh_reply.rs` branches just before the person's
request the reply answered (`before: true`, as "Ask again") and starts an
attended turn there that sends it again, its text as submitted. The turn's
`TurnInput.reply_request` (`ReplyControlRequest`: `plugin`, `control`,
`reply`, `text`, `data`) becomes the turn's slot context, and
`PluginCallContext::for_plugin` in `isolate_slot` hands it, as
`context.replyRequest`, only to that plugin's hooks, slots and steps. It is
refused, leaving no branch, while the session's turn slot is claimed or
queued input stands, and for a reply whose turn has no person-authored
request. An invalid step ID in `on_step_failure` also refuses the reply
before a branch is opened. The control then fails (`runtime_error`) with the handler's
message and the reason. The web client opens `started_reply.branch` through
the conversation store's `openBranch`. Audit events, all with the session:

| Event | When | Write failure |
|---|---|---|
| `plugin_reply_control_started` | before the handler runs | the handler does not run (500) |
| `plugin_reply_control_call` | before each tool call | the call does not run; the handler gets the failure |
| `plugin_reply_control_call_handed_over` | when a call is handed to execution as other than it was raised (a hook's rewrite, normalised arguments), before its work starts, with `admitted_as`; `admitted_as: null` when it comes back to wait on a location question | logged; the call goes on |
| `plugin_reply_control_call_settled` | after each tool call, with `admitted_as` where the call ran as other than raised | the call has run; the handler is told it failed (`HostUnavailableError`) |
| `plugin_reply_control_invoked` | after the handler, with `outcome` `succeeded`, `fresh_reply_not_started` (the handler finished but the fresh reply it asked for was refused), `failed` or `interrupted`, every call, and `fresh_reply` (`data` with `thread_id` and `turn_id`, or `not_started`) | the action's effects stand unrecorded; the request returns 500 |

The action ends as `interrupted` if a question times out under `interrupt`,
the gateway or calling agent stops, or the plugin or conversation is removed.

A client changing session permissions also interrupts running reply actions
if either condition holds (`PermissionChoice::narrows`).

- The new preset is earlier in this order than the previous one —
  `workspace`, `takes_what_it_needs`, `unrestricted_but_asks`, `unrestricted`.
- `ask_before_changes` changes from `false` to `true`, even if the preset
  stays the same or becomes less restrictive.

An agent switching its own session directly leaves running actions in
place (`permission_preset::switch`).

If Swage could not record the outcome of an agent's action, the next
gateway start records it as `interrupted`. For an action a person started,
the `plugin_reply_control_started` event stands alone.
