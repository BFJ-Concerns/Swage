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
>   stored data and configuration. From further back it may open too; where
>   it does not, the refusal names the releases it opens from. A data root
>   made by 0.0.1 is not carried. A build of main between releases may refuse a data root an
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
| **Providers** | Anthropic, OpenAI Chat Completions and Responses, Google, OpenRouter and plugin adapters; the installed Codex, Antigravity and Claude Code programs, each on its own sign-in; retries; interactive turns honour the selected model's provider; per-model reasoning effort, and how far a model's earlier reasoning is sent back to it |
| **Tools** | File read/write/edit/search, shell, URL fetch, web search¹, a Chromium browser¹, Python execution¹, memory, a knowledge base with citations, schedules, workflows, and agent-built *surfaces* |
| **Safety** | Per-tool permissions with interactive approvals, grants that narrow as work is delegated, per-turn bubblewrap sandboxing with Landlock on supported kernels, and credential leak detection with redaction |
| **Workflows** | A JavaScript workflow engine (V8, one isolate per run) whose runs are journalled: a run interrupted by a crash or restart replays and carries on. Token budgets per provider route, durable parking on long timers, and runs that pause on a decision until you or an agent answers it |
| **Automation** | Schedules that start or continue sessions and can run a script first or alone, external channels (Telegram¹), delivery targets, and remote *devices* that dial in and execute tools on other machines |
| **Context** | Scriptable context assembly, compaction, and recovery for sessions that keep failing: separate readers diagnose what went wrong and the session continues from their notes |
| **Interfaces** | Web UI, desktop shell and CLI; a wire contract defined once in Rust and projected to TypeScript, JSON Schema and OpenAPI |

¹ Needs something outside Swage; see [Optional capabilities](#optional-capabilities).

## Quick start

The supported build targets x86-64 Linux with glibc. Install the Rust toolchain
with [rustup](https://rustup.rs/) (the version is pinned by
`rust-toolchain.toml`) and **Node 24 with npm**. The frontend dependencies
support Node 22 from **22.13.0**, or **24 and later**; Node 24 is recommended.

Building needs a C toolchain, `pkg-config`, and Perl and make, which compile
the OpenSSL that Swage speaks to older servers with.
The per-turn sandbox needs
[bubblewrap](https://github.com/containers/bubblewrap). On Debian/Ubuntu,
install these packages, plus Git for cloning the repository and curl for fetching V8:

```bash
sudo apt-get update
sudo apt-get install -y build-essential perl pkg-config bubblewrap git curl ca-certificates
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

The `PATH` change applies to this terminal only. In each new terminal, repeat
the `export PATH` command from the repository root. Examples using
`./target/debug/swage` also assume the repository root. To keep a release
build with the web UI in it in `~/.local/bin`, run `just install`, which needs
the [just command runner](https://just.systems/); see [Install a
build](docs/interfaces-and-tooling.md#install-a-build).

Choose one of the following starts. The gateway can run before you set up
a provider.

**For a trial**, use a fresh data directory and a separate port. Run these
commands together from the repository root. Open the address Vite prints
and follow [Choose how agents run](#choose-how-agents-run). When you finish,
press Ctrl+C to stop the web UI, then stop the trial gateway in the same
terminal.

```bash
trial_home=$(mktemp -d) &&
  SWAGE_HOME="$trial_home" ./target/debug/swage gateway start --port 3100 &&
  (cd frontend && npm ci && npm run build && SWAGE_GATEWAY_URL=http://127.0.0.1:3100 npm run dev -- --port 5174)
```

```bash
SWAGE_HOME="${trial_home:?Use the terminal that started the trial}" ./target/debug/swage gateway stop
```

The trial keeps its files in `$trial_home`, including any keys you entered.
This separates Swage's data. Agents can still work on your machine.

**For your usual installation**, start the gateway and web UI from the
repository root.

```bash
./target/debug/swage gateway start          # listens on 127.0.0.1:3000
(cd frontend && npm ci && npm run build && npm run dev)
```

### Choose how agents run

Open the address Vite prints, normally `http://localhost:5173` or
`http://localhost:5174` for the trial. On a new installation with no preset in
`config.toml`, Swage asks **How should your agents run?** Choose the default
for new sessions and press **Use this**. Skipping saves **Only what you
gave it**.

| Choose | When to use it |
|---|---|
| **Only what you gave it** | Start here if you want to decide when an agent gets another tool or works outside the folders you gave it. Sandboxed commands can still read much of the machine. |
| **Gets what it needs** | Let the agent name extra tools, folders, sites and local services as it works. It gets them for the run without asking, except for what you put on the short list. |
| **No limits, but asks about the short list** | Give it broad access from the start while keeping the short list of things you want to approve. |
| **No limits** | Use only for work you trust to run as you. Commands run without the sandbox and can change Swage's own files. This skips the short list too. |

The short list starts with administrator rights, running outside the
sandbox, private keys and Swage's data. You can
review it in **Settings → Security** and change the default there. For one
conversation, choose under **Permissions** beside the topic. To approve
each command or edit, open the button beside that menu and tick **Ask me
before it changes anything**. Denied tools stay denied. Check any warning beside your
choice before relying on it. See [Permission
presets](docs/agents-and-permissions.md#permission-presets) for the limits
of each choice.

[Administrator commands](docs/guides/run-administrator-commands.md) run
outside the sandbox, locally or over SSH. Keep **Run commands as an
administrator** on the short list if you want to approve them. **No limits**
skips that question even when the command uses a stored password.

### Connect a model

Open **Settings → Providers**.

1. Choose **Add provider** and the kind for your endpoint: **OpenAI** for
   OpenAI's own models, **OpenAI compatible** for a proxy or local server that
   offers an OpenAI-style API. Swage finds out which of OpenAI's APIs each
   model answers. For an OpenAI-family proxy, fill in its **Base URL**,
   including its API prefix such as `/v1`; other protocols use different paths
   (see [Provider setup](docs/interfaces-and-tooling.md#provider-setup)). For
   **OpenAI compatible**, enter a provider name and URL, then choose **Add
   this provider** to open its fields.
2. The provider you added is open, with its **Base URL** first and its
   **API key** below. Paste the provider key into **API key** and wait for
   the saved notice: the field then says the key is stored, under a name
   taken from the provider such as “OpenAI API key”. Swage stores the key
   encrypted, and you need no environment variable for it. If the provider
   refuses the key, the field says so, and a new key goes in the same field.
   On a later visit each provider is a closed heading that opens when you
   choose it.
3. Once the provider is saved, Swage reads its model listing and offers
   every chat model it names, each on a row that opens with a switch: on,
   the model is offered wherever a model is chosen. Until you choose a
   default, Swage chooses one, at first the first offered model by key, and
   Settings says so. Choose **Refresh models** to read the listing again.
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
- [Run in a container](docs/run-in-a-container.md) — the data volume, the
  published port, pairing and the sandbox.
- [Workflow engine](docs/workflow-engine.md) — how scripts run, replay after a
  restart, spend their budgets, park, and account for how they ended.
- [Interfaces and tooling](docs/interfaces-and-tooling.md) — provider setup and
  credentials, the turn inspector, branching, surfaces, devices, schedules,
  Telegram, recovery exports, writing plugins, and the API reference with its
  errors.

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
the same environment you started with. When the gateway is the main process of
a systemd service, `gateway restart` restarts that service and waits for the
new process to answer its health endpoint. Before stopping the gateway, a
restart checks that the next start points to the directory the running gateway
holds, recognises the store and can read any provider placement file. Keep the
path and service configuration stable while systemd starts the replacement.
The unit's `ExecStart` must run the gateway directly, and the restart is
refused for a unit that sets another start or stop command or changes which
files the service sees ([Restarting a systemd
service](docs/interfaces-and-tooling.md#restarting-a-systemd-service) lists
the settings). A service restart refuses `--host`, `--port`, `--foreground`
and `--log-file`, which belong in the service's own configuration. It waits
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
for secret backends and the labelled legacy `api_key_env` route. Codex,
Antigravity and Claude subscription take no key: they run on the sign-in of a
[program installed on Swage's
computer](docs/interfaces-and-tooling.md#providers-that-run-an-installed-program).
[Codex auth
store](docs/interfaces-and-tooling.md#codex-auth-store) says where Codex's
sign-in is kept.

### Sandboxing and approvals

The first three [ways of running](#choose-how-agents-run) use the sandbox
by default. On the gateway, sandboxed tools use bubblewrap and, where the
kernel supports it, Landlock. Tools that need live gateway state run in the
gateway process. Remote sessions use the device's execution path.

If the sandbox cannot start, an attended turn asks whether to continue
without it. Unattended work fails. See [A machine that cannot
sandbox](docs/agents-and-permissions.md#a-machine-that-cannot-sandbox) for
the effect of an earlier answer or `sandbox.allow_degraded_execution`.

To run a topic without the sandbox, set this in its `config.toml`; its turns
then record that the sandbox was switched off, so the audit trail says they
ran unconfined by choice rather than degraded:

```toml
[sandbox]
enabled = false
```

When a [tool needs approval](docs/agents-and-permissions.md#default-grants)
and nobody is there to answer, the agent continues without the call and
leaves the question with you.

If an agent uses Swage's own tools to change how freely agents run or
what waits for your yes, Swage tells you afterwards. Changes made by
editing a file such as `config.toml` don't trigger that notice.

### Optional capabilities

These register or work only when their prerequisite is present:

| Capability | Prerequisite |
|---|---|
| Web search | A self-hosted [SearxNG](https://github.com/searxng/searxng) instance, configured under `[tools.search]` with `provider_type = "searxng"` and its `base_url` ([details](docs/agents-and-permissions.md#search-configuration)) |
| Browser tool | A Chromium or Chrome binary. Swage uses `binary_path` in `[tools.browser]` first, then `SWAGE_BROWSER_BIN`, then searches `PATH` for `chromium`, `google-chrome-stable` or `chromium-browser`. |
| Python execution | A Python runtime: one named by `runtime_path` under `[tools.python_execute]`, a bundled runtime in a `python` directory beside the `swage` binary or at `~/.swage/python`, or else `python3` or `python` on `PATH`. Without one, agents aren't offered the tool, and a call of it is refused with the reason. |
| Telegram channel | A BotFather token. In `[channels.telegram]`, set `bot_token_secret_ref` to a governed secret of kind `channel_token`, or use the legacy `bot_token_env` to name an environment variable. The secret reference takes precedence. |
| Voice | A provider with OpenAI's audio API (below) |

### Voice

Speech transcription and synthesis are optional. They need a provider with
OpenAI's audio API, such as OpenAI or OpenRouter, plus a model for each, set
in `config.toml` or under **Settings → Voice**. It need not be the provider of
your default model. See [Voice
configuration](docs/agents-and-permissions.md#voice-configuration).

### Where things live

The data root is `~/.swage/` unless you set `SWAGE_HOME`. When
`SWAGE_HOME` is unset and `XDG_RUNTIME_DIR` is set, runtime metadata
uses `$XDG_RUNTIME_DIR/swage/metadata.json`. See [Lifecycle](#lifecycle) for the lookup
order. The data root contains:

- `config.toml` — providers, models, sandboxing and platform settings.
- `provider-calls.toml` and `service.json` — which plugins stand around
  provider calls, and the address saved for the gateway to listen on, where
  you have set them.
- `gateway-token` — the token paired clients hold.
- `secrets/managed-secret.key` — the key to the secrets kept in `swage.db`,
  your provider keys among them. Back it up with the database: neither is of
  use without the other.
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
  knowledge base and workflow runs. A store already in this build's form opens
  as it is, whichever build made it. A store made by a release this build
  upgrades from opens with all its data, converted to this build's form where
  it needs to be. A conversion that fails or is cut off leaves the store as it
  was, so the next start tries again. Any other store is refused and left
  untouched, and the refusal says which release the store comes from, as far
  as this build knows, which releases this build opens, and what to do. One
  gateway, or one start, holds a data root at a time.

Configuration cascades Global → Topic → Agent; the more specific level
extends or shadows the more general one.

### Network binding

The gateway listens on `127.0.0.1:3000` by default. Set `[server] host` and
`port` in `config.toml`, or pass `--host`/`--port` to `gateway start`. An
address saved with `swage gateway set-defaults` comes before `config.toml`,
and one on the command line before both:

```bash
./target/debug/swage gateway start --host 192.0.2.10 --port 3000
```

Bound to any address but loopback, the gateway serves another machine only
once that client has paired: run `swage gateway pair` on the gateway's
machine for a one-time code and enter it on the client, which remembers the
gateway's token from then on. A few wrong codes spend every outstanding code.
Requests from the gateway's own machine need no pairing when they arrive over
loopback or the gateway is bound to one address of that machine; bound to every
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

A container does not take the place of the per-turn sandbox, and commonly
stops it from working until it is given what bubblewrap needs. [Run in a
container](docs/run-in-a-container.md) covers the volume, the published
port, pairing and the sandbox.

### A second, isolated instance

Use the [trial commands in Quick start](#quick-start). `SWAGE_HOME` gives
the second gateway its own store and runtime metadata. The gateway's
`--port` must match the port in `SWAGE_GATEWAY_URL`, which tells the
development web UI where to send requests.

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
