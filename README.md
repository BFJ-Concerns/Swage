# Swage

**A self-hosted platform for running AI agents you can see inside.**

Swage is an always-on gateway that runs agents on your own hardware — in
conversation, on a schedule, or in scripted multi-agent workflows. Swage
stores an audit trail locally. The turn inspector lets you review saved
context, tool calls and the permissions a turn ran under.

It is written in Rust (gateway, agent runtime, workflow engine, sandbox) with
a Svelte 5 web UI and an Electron desktop shell.

![A Swage conversation: the agent runs a Monte Carlo script with its Python tool, then reports the results as a table](docs/images/conversation.png)

> [!WARNING]
> **Swage is very early alpha.**
>
> - **Upgrades keep your data between releases, not between builds.**
>   Releases that share a 0.x number form a line. Upgrading to a later
>   release of the same line, or into the next line, keeps a data root's
>   stored data and configuration; from further back, upgrade through a
>   release of each line in between. A data root made by 0.0.1 is not
>   carried. A build of main between releases may refuse a data root an
>   earlier build made, and leaves it as it was. A release's notes name
>   anything it could not carry and any setting it no longer accepts. APIs
>   change without deprecation periods.
> - **Single operator, Linux only.** One person's gateway on their own
>   machine, by design. Sandboxing relies on Linux (bubblewrap, Landlock).
> - **Private networks only.** When bound beyond loopback, the default
>   access gate requires pairing from remote clients. A proxy connecting
>   over loopback needs its own access restrictions.

## Why Swage

- **Context assembly.** A named assembly selects the orientation, operator
  instructions, `AGENTS.md` guidance, skills, memory and history for a turn.
  The web UI's turn inspector shows the saved assembly decisions. Assemblies
  are swappable and can be scripted in JavaScript.
- **Local audit.** Swage stores turns, tool calls, approvals, assembly
  decisions, configuration changes and workflow journals in SQLite. Some
  recording failures leave gaps. For example, a turn can continue after a
  failed context snapshot write if Swage records that the snapshot is missing.
- **Experiments.** Swage can select variants per session for context
  assembly and the working norms a model receives. Swage records the
  selection or uses the default if it cannot save the choice. Switch
  experimentation off globally or per location for new sessions.

<p align="center">
  <img src="docs/images/turn-context.png" alt="The turn context inspector: which assembly built the turn, each context element, where it came from, and its estimated token cost" width="85%">
  <br><em>The turn inspector shows the recorded context for a reply.</em>
</p>

## What it does today

| Area | What's there |
|---|---|
| **Providers** | Anthropic, OpenAI Chat Completions and Responses, Google, OpenRouter and plugin adapters; retries; interactive turns honour the selected model's provider; per-model reasoning effort, and how far a model's earlier reasoning is sent back to it |
| **Tools** | File read/write/edit/search, shell, URL fetch, web search¹, a Chromium browser¹, Python execution¹, memory, a knowledge base with citations, schedules, workflows, and agent-built *surfaces* |
| **Safety** | Per-tool permissions with interactive approvals, grants that narrow as work is delegated, per-turn bubblewrap sandboxing with Landlock on supported kernels, and credential leak detection with redaction |
| **Workflows** | A JavaScript workflow engine (V8, one isolate per run) whose runs are journalled: a run interrupted by a crash or restart replays and carries on. Token budgets per provider route, durable parking on long timers, and runs that pause on a decision until an agent answers it |
| **Automation** | Schedules that start or continue sessions, external channels (Telegram¹), delivery targets, and remote *devices* that dial in and execute tools on other machines |
| **Context** | Scriptable context assembly, compaction, and recovery for sessions that keep failing: separate readers diagnose what went wrong and the session continues from their notes |
| **Interfaces** | Web UI, desktop shell and CLI; a wire contract defined once in Rust and projected to TypeScript, JSON Schema and OpenAPI |

¹ Needs something outside Swage; see [Optional capabilities](#optional-capabilities).

## Quick start

The supported build targets x86-64 Linux with glibc. Install the Rust toolchain
with [rustup](https://rustup.rs/) (the version is pinned by
`rust-toolchain.toml`) and **Node 24 with npm**. The frontend dependencies
support Node 22 from **22.13.0**, or **24 and later**; Node 24 is recommended.

Building needs a C toolchain and `pkg-config`.
The per-turn sandbox needs
[bubblewrap](https://github.com/containers/bubblewrap). On Debian/Ubuntu,
install these packages, plus Git for cloning the repository and curl for fetching V8:

```bash
sudo apt-get update
sudo apt-get install -y build-essential pkg-config bubblewrap git curl ca-certificates
```

Clone the repository, build the binary, and add its directory to this
terminal's `PATH`:

```bash
git clone https://github.com/BFJ-Concerns/Swage.git && cd Swage
cargo run --locked -p fetch-v8
cargo build --bin swage
export PATH="$PWD/target/debug:$PATH"
```

The fetch command downloads the V8 static library and verifies its checksum
against `v8-archive.toml`. The repository's `just` build and verification
recipes run this step automatically. The manifest pins an archive only for
`x86_64-unknown-linux-gnu`. To try compiling V8 for another target, see
[Building V8 from source](docs/interfaces-and-tooling.md#building-v8-from-source).

The `PATH` change applies to this terminal only. In each new terminal,
repeat the `export PATH` command from the repository root. Examples using
`./target/debug/swage` also assume the repository root. To keep a release
build with the web UI in it in `~/.local/bin`, run `just install`; see
[Install a build](docs/interfaces-and-tooling.md#install-a-build).

Testing the source build needs the [just command runner](https://just.systems/)
and, for the default Rust runner, [cargo-nextest](https://nexte.st/docs/installation/).
From the repository root, run:

```bash
just test
# or, without cargo-nextest:
SWAGE_TEST_RUNNER=cargo just test
```

See [Build and test commands](docs/interfaces-and-tooling.md#build-and-test-commands)
for the desktop and browser prerequisites.

Start the gateway; it can run before a provider is configured. To try
Swage without touching a real installation, start it with `SWAGE_HOME`
pointing at a throwaway directory instead, as in
`SWAGE_HOME=/tmp/swage-try ./target/debug/swage gateway start`; if Swage is
already running, also give it its own port, as in
[A second, isolated instance](#a-second-isolated-instance).

```bash
./target/debug/swage gateway start          # listens on 127.0.0.1:3000

# In another terminal, from the repository root:
# install and build the frontend, then serve the web UI on http://localhost:5173
(cd frontend && npm ci && npm run build && npm run dev)
```

Open `http://localhost:5173`, then **Settings → Providers**:

1. Choose **Add provider** and the kind for your endpoint. For GPT-family
   models over the Responses API, choose **OpenAI Responses**
   (`protocol = "openai-responses"`). **OpenAI** and **OpenAI compatible**
   use Chat Completions (`protocol = "openai"`). For an OpenAI-family proxy,
   fill in its **Base URL**, including its API prefix such as `/v1`;
   other protocols use different paths (see [Provider setup](docs/interfaces-and-tooling.md#provider-setup)).
   For **OpenAI compatible**, enter a provider name and URL, then choose
   **Connect** to open its fields.
2. Paste the provider key into **API key** and wait for the saved notice
   and stored credential indicator. Settings stores an encrypted governed
   secret and writes `api_key_secret_ref`; no key export is needed.
3. Once the provider is saved, Swage reads its model listing and offers
   every chat model it names, each on a row that opens with a switch: on,
   the model is offered wherever a model is chosen. Until you choose a
   default, Swage chooses one, at first the first offered model by key, and
   Settings says so. Choose **Read listing** to read the listing again.
   Where the provider serves no listing, enter a model ID it serves beside
   **Add model**. Choose **Make default** on a model's row to make it the
   default, or **Keep as default** on the row Swage chose to keep that one,
   and wait for autosave confirmation.

Provider and model changes saved here apply to new turns without a gateway
restart. For file-based configuration, see
[Provider setup](docs/interfaces-and-tooling.md#provider-setup); restart the
gateway after hand-editing `config.toml`. A model's `provider_id` selects
its route, including the saved protocol and URL. An unusable route fails
visibly instead of silently using another configured provider.

Choose **Sessions** in the bar on the left, and in the new session it opens ask
for a small tool action, such as using the shell to print the working
directory. Handle any sandbox or tool approval when it appears, after
provider setup. [First session](docs/first-session.md) covers topics
and workspaces; neither is required for a first conversation.

## Documentation

- [First session](docs/first-session.md) — topics, attaching a repository as
  a workspace, and revoking its trust.
- [Agents and permissions](docs/agents-and-permissions.md) — agent
  definitions, `AGENTS.md` guidance, effort, tool permissions, approvals,
  sandboxing and experimentation controls.
- [Workflow engine](docs/workflow-engine.md) — how scripts run, replay after a
  restart, spend their budgets, park, and account for how they ended.
- [Interfaces and tooling](docs/interfaces-and-tooling.md) — the turn
  inspector, branching, surfaces, devices, credentials, the API error
  contract, and the published API reference.

## Running a gateway

### Lifecycle

The gateway detaches by default and writes its log to `gateway.log` in its
data root (`~/.swage/`, or `$SWAGE_HOME` when set). Use `--log-file PATH` for
another destination, or `--foreground` to keep it attached:

```bash
./target/debug/swage gateway start --foreground
./target/debug/swage gateway stop
```

The CLI finds the running gateway through a metadata file: under
`$SWAGE_HOME/run/` when `SWAGE_HOME` is set, otherwise under
`$XDG_RUNTIME_DIR/swage/`, falling back to `~/.swage/run/`. Run `stop` with
the same environment you started with. When
the gateway is the main process of a systemd service, `gateway restart`
restarts that service and waits for the new process to answer its health
endpoint. Before stopping the gateway, a restart checks that the next
start points to the directory the running gateway holds, recognises the
store and can read any provider placement file. Keep the path and service
configuration stable while systemd starts the replacement. A service
restart refuses `--host`, `--port`, `--foreground` and
`--log-file`, which belong in the service's own configuration. It waits
longer while the restarted gateway carries its store forward.

When the store was made by an earlier release this build carries forward
from and needs rebuilding (see [Where things live](#where-things-live)),
`gateway start` says on its error output that it is carrying the store
forward, rebuilds it, says when it has, and only then reports the gateway
started.

`swage generate-completion bash` (or `zsh`/`fish`) prints a shell
completion script.

### Credentials

Use **Settings → Providers** to store a governed credential, or configure
`api_key_secret_ref` with an existing secret reference. See
[Provider credentials](docs/interfaces-and-tooling.md#provider-credentials)
for secret backends, the labelled legacy `api_key_env` route and supported
Codex-family API routes. [Codex auth store](docs/interfaces-and-tooling.md#codex-auth-store)
gives the disabled integration's credential location.

### Sandboxing and approvals

Per-turn sandboxing is on by default. Sandbox-eligible tool calls run under
bubblewrap, with Landlock restrictions on kernels that support it. Tools
that need live gateway state run in the gateway process for local sessions.
Sessions targeting a remote device use that device's execution path. If
sandbox setup fails, an attended turn under the Workspace preset asks
whether to continue without the sandbox. Any other turn fails and reports
the cause. `sandbox.allow_degraded_execution = true`
skips that approval.

To run a topic without the sandbox, set this in its `config.toml`; its turns
then record that the sandbox was switched off, so the audit trail says they
ran unconfined by choice rather than degraded:

```toml
[sandbox]
enabled = false
```

Each session runs under a permission preset, switched from the conversation:
**Workspace** (the default) works inside the sandbox and asks before
reaching beyond the workspace, **Read-only** refuses every change, and
**Unrestricted** asks nothing and runs without the sandbox. The default
`require_approval` list is empty. Add tools to that list to review their
calls in attended turns. Unattended turns pass tool and hook review
automatically, and requests beyond their location grants go to the request
judge.
[Agents and permissions](docs/agents-and-permissions.md#permission-presets)
covers the presets, what the sandbox confines, and how approvals work.

### Optional capabilities

These register or work only when their prerequisite is present:

| Capability | Prerequisite |
|---|---|
| Web search | A self-hosted [SearxNG](https://github.com/searxng/searxng) instance, configured under `[tools.search]` with `provider_type = "searxng"` and its `base_url` ([details](docs/agents-and-permissions.md#search-configuration)) |
| Browser tool | A Chromium or Chrome binary. Swage uses `binary_path` in `[tools.browser]` first, then `SWAGE_BROWSER_BIN`, then searches `PATH` for `chromium`, `google-chrome-stable` or `chromium-browser`. |
| Python execution | A Python runtime: one named by `runtime_path` under `[tools.python_execute]`, a bundled runtime in a `python` directory beside the `swage` binary or at `~/.swage/python`, or else `python3` or `python` on `PATH`. Without one, the tool stays offered and refuses each call with the reason. |
| Telegram channel | A BotFather token. In `[channels.telegram]`, set `bot_token_secret_ref` to a governed secret of kind `channel_token`, or use the legacy `bot_token_env` to name an environment variable. The secret reference takes precedence. |
| Voice | An OpenAI-protocol provider that serves the audio APIs (below) |

### Voice

Speech transcription and synthesis are optional. They need an
OpenAI-protocol default provider whose endpoint serves the audio APIs, plus a
model for each, set in `config.toml` or under **Settings → Voice**:

```toml
[voice]
transcription_model = "whisper-1"
speech_model = "tts-1"
```

### Where things live

The data root is `~/.swage/` unless you set `SWAGE_HOME`. When
`SWAGE_HOME` is unset and `XDG_RUNTIME_DIR` is set, runtime metadata
uses `$XDG_RUNTIME_DIR/swage/metadata.json`. See [Lifecycle](#lifecycle) for the lookup
order. The data root contains:

- `config.toml` — providers, models, sandboxing and platform settings.
- `AGENTS.md` and `instructions/*.md` — operator guidance read into every
  turn, layered after the built-in orientation. Workspaces may carry their own
  `AGENTS.md`.
- `skills/<name>/` — skills, one directory each.
- `topics/<topic>/` — a topic's own instructions, skills, per-agent overlays,
  memory and knowledge base.
- `general/` — the default topic's configuration, instructions, skills,
  agent overlays, memory and knowledge base.
- `scratch/` — working directories for sessions without a workspace.
- `swage.db` — the SQLite store: conversations, turns, the audit trail, the
  knowledge base and workflow runs. A store already in this build's form
  opens as it is, whichever build made it. A store made by a release this
  build upgrades from, as `CHANGELOG.md` lists them, opens with all its
  data, converted to this build's form where it needs to be. A conversion
  that fails or is cut off leaves the store as it was, so the next start
  tries again. Any other store is refused and left untouched, and the refusal
  says which release the store comes from, as far as this build knows, and
  what to do. One gateway, or one start, holds a data root at a time.

Configuration cascades Global → Topic → Agent; the more specific level
extends or shadows the more general one.

### Network binding

The gateway listens on `127.0.0.1:3000` by default. Set `[server] host` and
`port` in `config.toml`, or pass `--host`/`--port` to `gateway start`:

```bash
./target/debug/swage gateway start --host 192.0.2.10 --port 3000
```

Bound to any address but loopback, the gateway serves another machine only
once that client has paired: run `swage gateway pair` on the gateway's
machine for a one-time code and enter it on the client, which remembers the
gateway's token from then on. A few wrong codes spend every outstanding code.
Requests from the gateway's own machine need no pairing when they arrive over
loopback or from the one address the gateway is bound to; bound to every
address (`0.0.0.0`), a browser on the same machine that uses its network
address still pairs. The gate is a token,
not authentication for the public internet, so bind only to a trusted private
network such as a LAN or a tailnet. The host firewall must also allow the port
before other machines can connect. [Pairing beyond
loopback](docs/interfaces-and-tooling.md#pairing-beyond-loopback) covers each
client and how the gate can be relaxed.

The gateway's own outbound connections, to model providers and elsewhere,
prefer post-quantum TLS and fall back to classical algorithms for servers
that offer nothing else. [Outbound
connections](docs/interfaces-and-tooling.md#outbound-connections) says what
they offer, and which connections keep their own TLS.

### Running in a container

The per-turn sandbox is what keeps an agent's commands away from the files
in the gateway's own data root, where its secret key, store and
configuration live: inside the sandbox the data root is hidden, apart from
what a turn is given there, such as its session's scratch folder, the
shipped skills' files and the folders of the skills active in the turn,
which it can read but not change. The sandbox hides
files; it does not keep a command from the gateway itself, and with the
sandbox's network open, as it is by default, a command can reach the
gateway's API over loopback. A container does not take the sandbox's
place. A container shields the host, but an agent's commands run as the
gateway's user inside it, beside the mounted data root.

At start the gateway tries bubblewrap with every namespace unshared, which
a container commonly does not permit, and where that fails it reports that
the machine cannot sandbox. Prefer giving the container what bubblewrap
needs, chiefly permission to create user namespaces, which a container
runtime's default security profile commonly withholds; the report at start
says whether the sandbox can run.

Where it cannot, `enabled = false` under `[sandbox]` switches it off, and
each turn's record then says so (`sandbox_disabled`). Commands an agent runs
can then read and change everything in the data root, and under the default
grants nothing asks before they run, so content an agent reads, such as a
web page or a repository, could steer those commands. Of the settings that
bear on this, only a denial stops the commands:

- Deny the code tools, `shell` and `python_execute`, under `[tools]`. The
  install's `deny` list holds for every turn, whatever a topic or agent
  sets.
- A read-only default preset (`permission_preset = "read_only"` at the top
  level of `config.toml`) refuses commands in a session that keeps it, but
  the person in the conversation, or an agent allowed to change the
  session's preset, can switch it to **Workspace** without a question, and
  a topic's own `permission_preset` replaces it.
- A review (`require_approval = ["shell", "python_execute"]`) pauses a call only
  in a session someone attends. A turn nobody attends, such as a schedule's
  or a channel's, or one that skips questions, runs the call without
  asking.

The rest of the setup:

- **One data root on a volume.** Point `SWAGE_HOME` at a directory on a
  mounted volume. The store, `config.toml`, the log and, with `SWAGE_HOME`
  set, the runtime metadata under `run/` all live there.
- **Bound inside, published to loopback.** Bind the gateway to every
  address inside the container and publish its port to the host's loopback
  alone, for example `-p 127.0.0.1:3000:3000`.
- **Pairing through the published port.** The access gate exempts only a
  request from loopback or from the one address the gateway is bound to,
  and bound to `0.0.0.0` there is no such address. A request through a
  published port arrives from the container network, typically its gateway
  address, so the gate treats it as coming from another machine: pair each
  client as for any network gateway. `access = "off"` under `[server]`
  skips pairing instead, which admits every program on the host that can
  reach the published port and anything on the container's network.

```toml
[server]
host = "0.0.0.0"
port = 3000
```

Only where the container cannot host the sandbox, switch it off and deny the
code tools, so that no turn runs commands beside the data root:

```toml
[sandbox]
enabled = false

[tools]
deny = ["shell", "python_execute"]
```

### A second, isolated instance

Give a development gateway its own data root and port, so it never opens
your real store or collides with the running instance; `SWAGE_HOME` also
gives it its own metadata file:

```bash
SWAGE_HOME=/tmp/swage-dev ./target/debug/swage gateway start --port 3100

# Point the dev web UI at it
(cd frontend && SWAGE_GATEWAY_URL=http://127.0.0.1:3100 npm run dev)
```

## Licence

Copyright © 2026 BFJ Concerns.

Swage is free software: you can redistribute it and/or modify it under the
terms of the GNU Affero General Public License as published by the Free
Software Foundation, either version 3 of the License, or (at your option) any
later version. See [LICENSE](LICENSE) for the full text.

The AGPL extends the GPL's source obligation to network use: if you run a
modified Swage as a service that others interact with, you must offer them
the source of your modified version.

Bug reports, questions and pull requests are welcome. Contributions are
accepted under the same licence.
