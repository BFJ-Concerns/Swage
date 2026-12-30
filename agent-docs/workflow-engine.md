---
description: Run lifecycle, journal/replay, budget partitions (including per-route), run detail (dispatch, provider rounds, usage, liveness, worktree completion, termination), terminal account (ending, worker partition, partial results, retention), parking, wake gate, worker sessions, cancellation, failure handover, and carried workflows
---

# Workflow engine

Workflow scripts run in isolated JavaScript environments. An interrupted
or parked run can replay recorded calls when it resumes.

## Run lifecycle

States: `running`, `completed`, `failed`, `cancelled`, `interrupted`,
`parked`.

| Request | Body | Result |
|---|---|---|
| `POST /api/topics/{id}/workflow-runs` | `{source, args, budget?}`: inline JavaScript source, JSON arguments and optional `WorkflowBudget`. | `WorkflowRun`, including the new run's `id`. |
| `POST /api/workflow-scripts/{id}/runs` | `{args, budget?}`: JSON arguments and optional `WorkflowBudget`. | `WorkflowRun` for the saved or carried script. |
| `GET /api/workflow-runs/{id}/standing` | None | `WorkflowRunStanding` with `state` and `open_decisions` only. |
| `GET /api/workflow-runs/{id}` | None | `WorkflowRunDetailResponse`. Read `run.state` and, when present, `run.final_output`, `run.error_message`, `run.handover` and `run.terminal_account`. The response also includes `journal`, `timer_wake_at`, `wake_metrics`, `holds` and `hold_metrics`. |
| `GET /api/topics/{id}/workflow-runs` | None; optional `?task=` | `{runs}`, each with its `terminal_account` |
| `POST /api/workflow-runs/{id}/cancel` | None | `WorkflowRun`; see [Cancellation](#cancellation) |
| `POST /api/workflow-runs/{id}/resume` | None | `WorkflowRun`. 409 for a run that is not `interrupted`; one owed an ending is given it instead of being replayed |
| `GET /api/topics/{id}/workflow-scripts` | None | Saved and carried workflows in `scripts`. |
| `POST /api/topics/{id}/workflow-scripts` | `{name, description, source, delivery_grant?, captured_sources_grant?}` (see [Script grants](#script-grants)) | `WorkflowScript`. A name is 1 to 64 ASCII letters, digits, `-` and `_`, unique in the topic. |
| `GET /api/workflow-scripts/{id}` | None | `WorkflowScriptDetail`, including `source`. |
| `PUT /api/workflow-scripts/{id}` | `{description?, source?, delivery_grant?, captured_sources_grant?}` (see [Script grants](#script-grants)) | `WorkflowScript` without source. A carried workflow returns 409. Save a same-named script in the topic to customise it. |
| `POST /api/workflow-runs/{id}/holds` | `{hold_id, verdict, note?}`: an open hold of this run and one of its `verdicts`. | `AnswerWorkflowRunHoldResponse`. A verdict outside the set is refused with 422 and kept in the hold's `rejections`; a hold of another run is 404. |
| `POST /api/workflow-runs/{id}/events` | `{kind, payload}`: a namespaced kind and JSON. | `PostWorkflowRunEventResponse`. |

For an argument-free script send `"args": {}`. The `workflow_run` tool starts
a workflow by name. A saved workflow can also fill the turn graph's succession
slot, or be an added step at any slot but `judge`. New top-level starts check
a soft cap of four active runs. Concurrent starts can all pass the
check. Child runs and resumptions bypass it, so more than four runs can
be active at once.

A returned script produces `completed` with `final_output`. Failure
produces `failed` with an error and handover. A parked or interrupted run
can replay its journal when it resumes.

### Script grants

- `delivery_grant` is an array of named targets. Use
  `{name, kind: "webhook", url, secret_ref?}` or
  `{name, kind: "surface", surface_id}` for a surface in the run’s topic.
  Pass the target’s name to `deliver()`. With no name it uses the first
  webhook.
- `captured_sources_grant` is a boolean, false by default on creation.
  Set it to true to let `capturedSources()` list the URLs and observation
  IDs captured by the run’s agent calls.

Read `has_delivery_grant` and `has_captured_sources_grant` in the response.
It omits target URLs and secret references. See
[Composition bounds](#composition-bounds) for which scripts can use each grant.

## Scripts

The isolate has no ambient access to I/O, timers, or clocks: `Date`, `Intl`,
`Temporal`, `WebAssembly`, `SharedArrayBuffer`, `Atomics`, `WeakRef` and
`FinalizationRegistry` are not defined. `Math.random` and host-locale methods
such as `toLocaleString()` throw `NondeterministicCallError`. Workflows obtain
external values through the host API so replay can reproduce them.

The heap and the combined backing stores of live buffers each have a 64 MiB
ceiling. Programs can use fixed-length buffers and typed arrays. Resizable
buffers are unavailable. A script can execute for up to 30 seconds without
yielding, excluding time spent waiting for a host call. Reaching a limit
ends the run. The `engine_terminated` audit event gives the reason as
`heap_limit`, `buffer_limit` or `time_limit`.

### Meta header

A script may open with `export const meta = { ... };` to declare portable
metadata. Fields: `name` (string), `description` (string), `task` (string —
opaque identity grouping runs of the same task), `argumentSchema` (JSON Schema
governing the workflow's arguments). Every start checks the arguments against the
schema before recording the call, including inline scripts, saved or
carried workflows, `workflow(name, args)` and turn-graph steps. Updates
read the header only when given `source`. Its `description` then overrides
a supplied description. The header is unavailable to the running script. Its
values are JSON: a `name`, `description` or `task` not in double quotes is
dropped without an error, and an `argumentSchema` or `modelRoles` that is not
strict JSON refuses the save or start (`invalid workflow meta <key>: …`).

### Worker model roles

`meta.modelRoles` maps each role name to an object. All four fields are
optional. Unknown fields are refused.

- `defaultModel` names a catalogue key or unique alias.
- `lightWork` selects the Light work model when no model is named.
- `overrideFrom` is an RFC 6901 JSON Pointer into the original arguments.
- `when` is a JSON Schema matched against those arguments. Omit it to
  include the role in every run.

Read the script’s `overrideFrom` paths before setting arguments. The
shipped `research-sweep` declares no model roles and passes no model to
its workers. It ignores `args.models`.

Swage skips each role whose `when` does not match. For each remaining
role it takes the value at `overrideFrom` if present (a non-blank string
is required), then falls back to `defaultModel` if absent. Catalogue keys
take precedence over unique aliases. If a named model can’t be resolved,
the start fails with `model role '<name>': <reason>`. If neither field
names a model, a `lightWork` role uses the Light work model where
available. Otherwise the role runs where a call naming no model does.
Resolved keys are stored in the run's `models.roles` (`null` for a role with
none), and the vendor family of the model each role runs on, where its name
shows one, in `models.role_families`; both stand apart from the arguments and
are reused on resume. Each child run captures its own roles.

These rules apply to `workflow_run` and saved workflows started by a
conversation’s turn graph.

- **A model that is named is read in its namer's catalogue.** Every model
  the run names (a role, a gate's `model`, a call's `model`, a held
  worker's `model` or `workerModel(role)`, and a declared `fallbackModel`,
  whichever catalogue the primary came from) is read in the catalogue of the
  conversation that started the run (`models.catalogue_topic_id` and
  `models.catalogue_agent_id`).
  For a delegated child that is the child's own, never the catalogue its
  handed model came from, so a key both hold reaches the child's endpoint.
  A model a call names wins over the called agent's own model and its
  `light_work` mark, for a held worker as for `agent()`. A model an agent's
  definition, its agent configuration or a task names is read in that
  agent's own catalogue. A task's model is the worker's only where nothing
  else names one: where the call names a model, and for its fallback, the
  task's other settings apply and its model is left unread, as it is on
  every turn of a session that holds its own model.
- **Work a conversation owns never falls to the Default.** Work that names
  no model runs on the conversation's model, recorded as `models.inherited`
  with `models.inherited_topic_id` and `models.inherited_agent_id` identifying
  the catalogue it came from. Requests go to that catalogue’s endpoint.
  Where that catalogue no longer offers it as that model
  (switched off, removed, or the key now naming another model), the start,
  the worker or the gate is refused by the model's name (in the run's
  failure, for a worker) before any other refusal, even where it was the
  last model offered, and including when the model is withdrawn while the
  run waits. A step run whose turn model is not the conversation's model
  takes the turn's model from the conversation's own catalogue.

A run no conversation started reads the models it names in its topic's
workflow catalogue, with no agent selected. Calls naming no model use
that catalogue’s Default unless the worker’s agent or task selects a
model. The recorded model choice identifies the source (`request`,
`light_work`, `conversation`, `configured_default`). Replay uses the
original catalogues even if the agent’s settings have changed.

A held worker’s later `send()` and a call continuing its `session` keep the
worker’s model. Its own work, delegations and workflows using that model
keep the endpoint from the catalogue it came from. Once the model’s
key is switched off, gone, or names another model, a continued turn is refused
by the model's name, and so is work the worker delegates that would run on
that model. Delegated work whose task or agent names a model, or that is
marked light where a Light work model is chosen, runs on that model and is not
refused. A delegation that would run on a model from the target agent's own
catalogue is refused with "No model is offered for …" first where every model
of that catalogue is switched off. A worker on its fallback records the
fallback’s scope and model while that turn runs.

`workerModel(role)` returns a captured key, or `null` for a role with none,
which on a call also overrides a model the defaults header gives.
`workerFamily(role)` returns the captured family or `null`. Both say what the
run started with and never which model did the work (*Role work*). Both are
defined before the defaults header is evaluated, so the header may call them. A name
that is not a string or not captured throws `InvalidAgentOptionError`
("no model role '<name>' applied when this run started"). The bindings are
read as `run.models` in the run detail response, where the two scopes are
`catalogue_topic_id`, `catalogue_agent_id`, `inherited_topic_id` and
`inherited_agent_id`, and as `metadata.models` in the `workflow_run` start
event.

### Role work

Use `served_model` and `served_family` in the journalled result to see
which model answered. A resumed run rebuilds its role totals from these
results. A missing `served_family` counts as unknown.

`role` on `agent()`, `agentStart()` or `session()` stands for
`model: workerModel(role)` and counts the call, or every `send()` to the
worker, as the role's work. `role` and `model` in one call's options, or
both in the defaults header, throw `InvalidAgentOptionError`, as does a role
the run did not capture. A call's own options decide before the header's: a call naming its
own `model` is not the header role's work, and a call naming its own `role`
does not run on the header's `model`.

- `roleWork(role)` returns `{ calls, answered, models, families, model,
  family }`: the calls made as the role's work, those that answered, the
  distinct catalogue keys and families that answered in the order first
  seen, and the single model and family where there is exactly one and no
  answer lacked it, else `null`. A call that failed or exhausted its schema
  attempts is in `calls` only.
- `familiesDiffer(a, b)` is the one definition of a check by a second
  family: `true` only where both sides answered, every answer on both came
  from a model of a known family, and no family answered on both. A side is
  a role name, one call's `answeredBy`, or an array of either; a `null`
  `answeredBy` is a call that did not answer and adds nothing.
- `isModelFamily(word)` tests whether a string names a recognised model family.
- `answeredBy` is `{ model, family }`, either part `null` where unknown, and
  `null` itself for a call that failed or exhausted its schema attempts. It
  is set on an `agentStart()` handle when the call completes, carried by
  the identity envelope, and read on a held worker for its latest turn.

Return any `readers`, `staffing` or `cross_family` fields explicitly. For
per-item coverage, compare each pair of `answeredBy` records separately.
A comparison by role alone can succeed when the roles answered for
different items.

### Defaults header

A script may open with `export const defaults = { ... };` before its body.
These are merged into every `agent()` / `agentStart()` call — call-site values
override, but `undefined` at the call site falls back to the default; `null`
clears it.

What the header gives a worker is settled as the worker opens:

- `session()` takes the header's creation options, `null` leaving one out, and
  every `send()` is sent what the worker was opened with, whatever the header
  sets. From the header a `send()` takes only `schema`, `maxAttempts`,
  `timeoutMs`, `phase`, `identity` and `minEffort`. The last three reach a held
  worker's turns from the header alone: as an option of `send()` itself each is
  refused with `HeldWorkerError`.
- A call that continues an earlier one (`session`) keeps the `agent`, `task`,
  `tools`, `skills`, `model` and placement its worker started with. The
  header's values for those are not asked of it. Its `effort`, `minEffort`,
  `fallbackModel`, `elements`, `variables` and `assembly` are chosen call by
  call, so the header gives them as it does to any call. Under a header `role`
  the call counts as the work of the role its worker was opened for, and of
  none where the worker was opened on a model of its own.

### Global API

| Function | Returns | Notes |
|---|---|---|
| `agent(prompt, options?)` | `Promise<Value>` | Await the agent's output. Every option is optional: a worker needs no `agent` or `task` definition (model, effort and prompt suffice; `agent` given but empty is refused with `AgentRequiredError`). Accepted options: `agent`, `task`, `tools`, `skills`, `model`, `role`, `fallbackModel`, `effort`, `minEffort`, `timeoutMs`, `cwd`, `isolation`, `schema`, `maxAttempts`, `label`, `phase`, `identity`, `session`, `worker`, `elements`, `variables`, `assembly`; any other key whose value is not `undefined` throws `UnknownAgentOptionError` before a worker spawns. Shapes and defaults are in *`agent()` options* below. |
| `agentStart(prompt, options?)` | Handle | Returns immediately with `.label`, `.done`, `.session`, `.workingDirectory`, `.answeredBy` and a `.result` promise. `.done` turns true when the call ends, answered or failed. An answer also updates the continuation token, the host-resolved working directory and who answered (*Role work*). Accepts the same options as `agent()`. |
| `session(options?)` | `Promise<HeldWorker>` | Opens a held worker. Creation options: `agent`, `task`, `tools`, `skills`, `model`, `role`, `fallbackModel`, `effort`, `cwd`, `isolation`, `elements`, `variables`, `assembly`, `label`. |
| `send(worker, prompt, options?)` | `Promise<Value>` | Runs the held worker's next sequential turn. Turn options: `schema`, `maxAttempts`, `timeoutMs`, `label`. |
| `staleness(worker)` | `Promise<StalenessReading>` | Returns `{stale, idleMs, thresholdMs, route}` from a journalled reading. |
| `close(worker)` | `Promise<void>` | Closes a held worker. Repeated calls with the same JS worker object are no-ops. |
| `wait({ watches?, timerMs? })` | `Promise<WakeResult>` | Races handle completions against a journalled timer. Returns `{wake: "completion", handle, value/error}` or `{wake: "timer"}`. |
| `roleWork(role)` | `{calls, answered, models, families, model, family}` | What answered the calls made as a role's work so far. Synchronous. See *Role work*. |
| `familiesDiffer(a, b)` | `boolean` | Whether two sides' answers came from known, separate model families. Synchronous. See *Role work*. |
| `isModelFamily(word)` | `boolean` | Whether a string names a model family. |
| `workflow(name, args?)` | `Promise<Value>` | Child workflow call. Present in every run but a child run. |
| `deliver(payload, options?)` | `Promise<EffectReceipt>` | Requires a [delivery grant](#script-grants). Send `{content: string, metadata?: Value}` with optional `{target?: string}`. An ungranted target rejects with `DeliveryNotGrantedError`. Returns `{delivered: bool, target: string, effect_seq: number}`, where `target` is `webhook` or `surface`. |
| `postEvent` | `Promise<Value>` | [Post an event](#event-posting) to this run and return the stored event. |
| `awaitEvent` | `Promise<Value>` | [Take the earliest matching event](#awaiting-events). An idle run can [park](#parking-conditions) while waiting. |
| `hold` | `Promise<{ hold_id, content, verdict, note, answered_by }>` | [Wait for a decision](#decision-holds). An idle run can [park](#parking-conditions) while waiting. |
| `gate({ criteria, model? })` | `Promise<Value>` | Evaluate pending events against a non-blank `criteria` string, optionally overriding the model. Missing or blank criteria raise `RunEventError` without a journal entry. An existing entry still replays. |
| `deliverEvents(upToSeq)` | `Promise<{ delivered }>` | Stamps pending events as delivered up to a sequence number. `{ up_to_seq: n }` is the same; `{ event_seq: n }` stamps that one alone. |
| `parallel(thunks)` | `Promise<Array>` | Run thunks concurrently and return results in input order. A thrown error usually logs the failure and leaves `null` in that slot. An admitted call with `identity: true` returns a [failure envelope](#identified-fan-in). [Pre-spawn author errors](#pre-spawn-author-errors) propagate. |
| `pipeline(items, ...stages)` | `Promise<Array>` | Call `stage(previous, item, index)` per item, starting with `previous = item`. A failed stage skips later stages for that item. Thrown errors follow the same rules as `parallel()`, including [identified failures](#identified-fan-in) and [pre-spawn author errors](#pre-spawn-author-errors). |
| `budgetSnapshot()` | `Promise<Value>` | Journalled budget reading, the one safe to branch on. Returns `{spent, remaining, working_remaining, closing_remaining, winding_down, per_route, usage_unavailable_calls}`. See [Budget reads](#budget-reads). Await it before reading a field: `(await budgetSnapshot()).remaining`; a field read off the unawaited promise is `undefined`. |
| `workerPlacements()` | `Promise<{paths: string[]}>` | Journalled list of isolated worktree paths from completed placement entries for this run. |
| `capturedSources()` | `Promise<{sources: Array<{url, observation_id}>}>` | Journalled list of captured URLs and their observation ids for this run's agent calls. Only present where the script has `captured_sources_grant` (see [Composition bounds](#composition-bounds)). |
| `budget.spent()` | `number` | Synchronous, not journalled — NOT safe for branching. See [Budget reads](#budget-reads). |
| `budget.remaining()` | `number \| undefined` | The top-level ledger's unused allowance, or `undefined` where there is no figure. Synchronous, not journalled — NOT safe for branching. See [Budget reads](#budget-reads). |
| `log(message)` | — | Adds a `log` entry to the journal. `console.log/warn/error` alias this. |
| `phase(title)` | — | Adds a `phase` entry to the journal. |

### `agent()` options

Every option may be omitted; `defaults` in the script header merge
beneath the call's own. Pass an options object. The engine checks the
normalised request for JSON compatibility after coercion. For example,
it converts a supplied `task` and the entries of `tools` and `skills`
with `String()`, so `tools: [42]` requests the name `"42"`. A non-array
`tools` or `skills` value other than `null` or `undefined` throws
`InvalidAgentOptionError` before dispatch.

| Option | Shape | Default | Meaning |
|---|---|---|---|
| `agent` | string | none (a bare worker) | Agent definition to run as; given but empty throws `AgentRequiredError`. |
| `task` | string | none | Task definition; refused on a continued `session` (select it when the worker is created). |
| `tools` | array of tool names | the worker's grants | Call-scoped allow-list, intersected with the dispatching context's and agent's grants: it narrows, never widens. |
| `skills` | array of skill names | none | Skills resolved before the child starts; they add context, not tool authority. |
| `model` | catalogue id or alias | the task's or agent's own model, else the Light work model where the agent is marked light and one is chosen, else the starting conversation's model, else (no conversation) the Default of the topic's workflow catalogue | Model to run on. |
| `role` | model role name | none | Runs the call on that role's model and counts it as the role's work; refused beside `model` (*Role work*). |
| `fallbackModel` | catalogue id or alias | none | Used only when `model` cannot begin the call. |
| `effort` | `off` `minimal` `low` `medium` `high` `xhigh` `max` | the continued session's recorded effort, else the model's default | Requested effort, mapped to what the model serves. |
| `minEffort` | an effort level | none | The call is refused before spawning if the model would serve it below this. |
| `timeoutMs` | number | none | Deadline of each attempt: a `fallbackModel` attempt starts it afresh. |
| `cwd` | path string | the run's own placement where it was given one, else none (the worker resolves its own working directory) | Worker directory; must lie within the dispatching context's granted roots. |
| `isolation` | `"worktree"` | none | Run the worker in a fresh git worktree of the repository `cwd` names; without `cwd` the call fails with `WorkerPlacementError`. See *Worktree completion*. |
| `schema` | JSON Schema object | none | The worker's answer must validate; see *Structured output extraction*. |
| `maxAttempts` | number | `3` | Total schema-validation attempts, the first included. |
| `label` | string | none | Name shown in the run detail and carried by identity envelopes. |
| `phase` | string | none | Groups the call in the journal and run detail. |
| `identity` | boolean | `false` | Resolve to the identity envelope (*Identified fan-in*). |
| `session` | the `session` value from an earlier call's handle (`{ session_id, thread_id }`) | none | Land this turn in that worker's session, continuing its conversation. See [Worker session continuity](#worker-session-continuity) for what such a call may not carry. |
| `worker` | held-worker id | none | Set by `send()`; must name a worker this run opened and has not closed. |
| `elements` | array of context element names | every discovered element | Load only these named elements (`elements/<name>.md` in the configuration hierarchy); a name not found is skipped with a warning. |
| `variables` | object of string to string | none | Template variables for this call, overriding session variables of the same name. |
| `assembly` | string | the configured assembly | Context assembly to use: an operator's JS assembly by name, or `"default"` for the built-in one. |

### Agent model fallback

`agent()`, `agentStart()`, and `session()` accept `fallbackModel`, a catalogue
model id. For a held worker it is a creation-only option, fixed with the rest
of the worker's execution envelope. The host uses it only when the requested
model is unavailable or the provider refuses or fails it before any output or
dispatched tool call; schema exhaustion and later failures do not fall back.
`session()` rejects with `HeldWorkerError` where either model is unavailable,
so a held worker's fallback serves only a provider failure on its first turn.
A completed `agent_call` result records `served_model`, the catalogue model
that actually served the call, and `served_family`, that model's family where
it is known. Continuation calls ignore `fallbackModel` and never make a
fallback attempt.

A refused server and key pair cannot be retried within the same
`LiveWork`, including under a different model or provider ID. Choose
a fallback on another account. A turn’s workflows and child workflows
inherit that state, including after parking in the same gateway process.
It does not survive a gateway restart. Without inherited state, each
worker call shares refusals across its own attempts and fallback.

A fallback after the provider failed the requested model is admitted against
the ledger for the fallback model's own route before it runs. A refusal there
fails the call with the requested model's failure and not with a budget error.
A fallback taken because the requested model could not be resolved is admitted
as the call itself, so its ledger can throw `BudgetWindDownError` or
`BudgetExceededError` (see [Attempt attribution](#attempt-attribution)).

### Effort floor

Set `minEffort` on `agent()` or `agentStart()` to the lowest acceptable
`effort` level. For held workers use the `defaults` header. Neither
`session()` nor `send()` accepts `minEffort` directly.

Swage uses the call’s `effort`, then a continued session’s recorded
effort, then the model’s default or its provider’s listed default.
With `minEffort` set, a missing effort, an omitted control or a level
below the floor raises `EffortFloorError` before a provider request.
The floor does not apply to the declared `fallbackModel`.

Check `effort_levels` in `model_list` before choosing a floor.

- **Named levels.** Swage rounds an unsupported reasoning level down to
  the nearest supported reasoning level, or uses the lowest if none is
  lower. It never rounds down to `off`. Asking for `off` on a model that
  cannot disable reasoning selects its lowest level.
- **Only `["off"]`, without `effort_switches_reasoning`.** Swage omits
  any other requested level. Even `minEffort: "off"` then raises
  `EffortFloorError`. Set both `effort` and `minEffort` to `"off"` to
  disable reasoning and meet that floor.
- **`["off"]` with `effort_switches_reasoning: true`.** Any other level
  switches reasoning on at the model’s own depth. Only a floor of
  `"off"` can be met.
- **Empty list.** The model has no effort control and cannot meet any
  floor.

The `model_list` tool reads the calling agent’s catalogue. Each entry
lists supported levels lowest first, the catalogue `id`, the provider’s
`model` name, any `aliases` and the vendor `family` (`claude`, `gpt` or
`gemini`) where known. The response’s `conversation_model`
(`{id, model, family?}`), left out where that model is no longer offered, is
the model the calling conversation is on: its `id` is what a call that opens a
new worker and gives no `model`, `agent` or `task`, in itself or in the
`defaults` header, runs on in a run that conversation starts. A call that
continues a worker with `session` keeps that worker's model. The ids it lists
are the ones `model` and `fallbackModel` accept.

### Structured output extraction

When a call supplies `schema`, the worker's response text is scanned for
JSON values — bare, inside a Markdown fence, or preceded by prose. Every
non-overlapping JSON value is validated against the schema in source order;
the final schema-valid value wins. A model may reason through provisional
values before delivering its result, so extraction tolerates surrounding
text and intermediate candidates. When no value passes validation after
`maxAttempts` attempts (including the first), `await agent(...)` and
`await handle.result` yield `null` by default. With `identity: true`, they
yield the identified envelope with `output: null`, `failure.message` and
`answeredBy: null`.

### Held workers

Use a held worker when successive tasks need the same worker's accumulated
conversation:

```js
const reviewer = await session({
  agent: "reviewer",
  skills: ["source-checking"],
  model: "careful",
});

await send(reviewer, "Inspect the evidence.");
const reading = await staleness(reviewer);
if (reading.stale !== true) {
  await send(reviewer, "Now assess the conclusion.", { maxAttempts: 2 });
}
await close(reviewer);
```

`session()` fixes `agent`, `tools`, `skills`, `model` or `role`, `effort`,
`cwd`, `isolation`, `elements`, `variables` and `assembly` at creation. The host resolves an omitted model and
effort at that point, so later configuration changes do not move the worker to
a different route. Script defaults contribute only creation fields when
opening a worker; per-turn defaults such as `maxAttempts` do not make
`session()` fail.

`task` is a creation option: give it to `session()`, never to `send()`.
The worker's first turn opens its session with that task definition
applied. Every later `send()` forwards the creation options again,
`task` included, together with the continuation token, and runs under the
task's instructions, permissions and output schema as they then stand, on the
model the worker's session records: the one it opened on, or the
`fallbackModel` that served it. `agent()` and `agentStart()` continuing a
`session` cannot name a task (`AgentCallError: task … cannot be selected on a
continued session`); the worker keeps the one it was created with.

`send()` accepts only `schema`, `maxAttempts`, `timeoutMs`, and `label` for the
new turn. A worker takes one turn at a time; a concurrent `send()` is refused
rather than queued. Each successful turn updates the worker's continuation
token and returns the turn output. Sending to a closed worker is refused.
Requested grants are fixed, but effective authority is re-derived at every
turn.

`staleness()` reports idle time since the last completed turn and compares it
with `worker_staleness_threshold_ms` on the worker's provider route. Test
`reading.stale === true` before treating the worker as stale. `null` means the
route has no threshold and the verdict is unknown; it does not mean fresh.
The reading is journalled, so replay returns the value on which the original
script branched.

Call `close()` on the success path so the journal records intent. Run-ending
return, throw, and cancellation also close every worker still open. Parking is
not a run-ending path: a parked run retains its workers for replay and resume.

### Identified fan-in

Setting `identity: true` on an `agent()` or `agentStart()` call opts it
into an envelope that preserves the call's identity through fan-in. The
envelope has five fields, with `failure` distinguishing its two forms:

```js
{ label, phase, output, failure, answeredBy }
// success: failure === null; output is the worker's value (which may itself be null);
//          answeredBy is { model, family }, the model that answered
// failure: failure === { message }; output === null; answeredBy === null
// label and phase are the call's own options, or null when it set none
```

A call that exhausts its schema validation attempts resolves to the failure
form. A standalone `agent()` or `agentStart().result` rejects on an
operational failure. Inside `parallel()` and `pipeline()`, an admitted
identified call that throws an operational failure becomes the
failure form (a pre-spawn author error still propagates), and `pipeline()`
stops that item at the failing stage and returns the envelope:

```js
const legs = await parallel(sources.map((s, i) => () =>
  agent(`Read ${s}`, { identity: true, label: `source-${i}`, schema })));
const failed = legs.filter((leg) => leg.failure !== null);
const outputs = legs.filter((leg) => leg.failure === null).map((leg) => leg.output);
```

### Pre-spawn author errors

Certain call options are validated before dispatch. An unknown agent option
(`UnknownAgentOptionError`), an empty `agent` (`AgentRequiredError`), an
invalid option value (`InvalidAgentOptionError`), an invalid prompt
(`InvalidAgentPromptError`), a schema that does not compile
(`InvalidAgentSchemaError`), an unresolvable `workflow()` reference
(`WorkflowReferenceError`), and `workflow()` arguments that are not JSON,
break the child's `argumentSchema` or give a model role the child refuses
(`WorkflowArgumentsError`) are all raised before the call spawns anything.
Inside `parallel()` or `pipeline()` a pre-spawn author error propagates out
and fails the run unless the script catches it.

### Composition bounds

Only a top-level run can start a child. Each child gets its own copy of
the parent’s budget settings. `workflow(name, args)` waits for a
`running` or `parked` child. For an `interrupted` child, it waits only
while `run.terminal_account` is `null`.

A `completed` child returns its output. A failed or cancelled child, or
an interrupted child with a terminal account, rejects the call with
`WorkflowCompositionError`. The parent’s `workflow_call` entry records
the failure. Replay returns that error. If the call was still waiting,
replay can resume the child, subject to [Cancellation](#cancellation).

Inline scripts have neither [script grant](#script-grants). Only saved
scripts with a delivery grant can use `deliver()`. Workflows carried by a
skill or saved from a conversation cannot deliver. A shipped workflow
can also have access to captured sources, as `research-sweep` does.

## Journal and replay

Calls whose result could change on replay are journalled, except for
the live [budget reads](#budget-reads) `budget.spent()` and
`budget.remaining()`. Check `status` for `started`, `completed` with a
result or `failed` with an error. A call that triggers wind-down has its own
[`wind_down` entry](#wind-down-trigger).

### Sequence numbering

Use `seq` for the order of calls and `completed_order` for the order
in which they settled.

### Replay matching

Keep requests at each sequence number identical across replays.
A mismatch raises `NondeterministicCallError` in the script.
`log()` and `phase()` skip an occupied sequence without comparing requests.

### Replay behaviour by status

| Recorded status | Replay behaviour |
|---|---|
| `completed` | Return the recorded result without re-executing. Concurrent calls wait for completion-order release. |
| `failed` | Return the recorded error without re-executing. |
| `started` | Work remains unsettled, for example after a crash between intent and settlement. Re-execute the work and settle the existing entry. |

An entry still open when the run ends shows `cut_short` with cause
`run_returned`, `run_failed`, `run_wound_down` or `run_cancelled`.
An `interrupted_without_resume` account leaves open entries unchanged.

### Completion-order preservation

Replay returns recorded results and errors in `completed_order` before
new replies. It skips `log` and `phase`, which need no reply. If the
script requests nothing for 30 seconds, outstanding replies can arrive
out of order.

### Journal entry kinds

| Kind | Source | Notes |
|---|---|---|
| `agent_call` | `agent()` / `agentStart()` | An interruption can leave a call `started` for replay. |
| `effect` | `deliver()` | Read `effect.idempotency_key`, `effect.effect_kind` and `effect.target_kind`. See [Effect recovery](#effect-recovery). |
| `log` / `phase` | `log()` / `phase()` | Read the text in `request.message`. |
| `workflow_call` | `workflow()` | Replay picks up the existing child. |
| `timer` | `wait()` | A timer that loses a race can remain `started` until the run ends. |
| `event` | `postEvent()` / `deliverEvents()` | Event posts and delivery stamps. |
| `await_event` | `awaitEvent()` | Records the matching event returned to the script. |
| `hold` | `hold()` | Records a decision hold and its resolved verdict. |
| `worker` | `session()`, `staleness()`, `close()` | Held-worker operations and readings. |
| `terminal_budget` | Run finalisation | Records the run's final budget reading. |
| `gate` | `gate({ criteria, model? })` | Wake-gate evaluations. Model calls run outside agent-call accounting. |
| `worker_placement` | Worker placement and `workerPlacements()` | Records placement operations and the run's worktree listing. |
| `captured_sources` | `capturedSources()` | Records the source-list reading. |
| `budget` | `budgetSnapshot()` | Recorded reading replayed, not re-read, to preserve branch determinism. |
| `wind_down` | Agent admission | Written when an agent call finds the working allowance exhausted; that call is refused with `BudgetWindDownError`. The completed entry names the ledger that wound down, `{"kind":"fallback"}` for the top-level ledger (unrelated to `fallbackModel`) or `{"kind":"provider_route","provider_route":"…"}`, which the error does not. A transition triggered by `budgetSnapshot()` writes no `wind_down` entry: the snapshot's own `budget` entry records `winding_down: true`. |

### Effect recovery

When replay finds a journal entry with `kind: "effect"` and
`status: "started"`, check the delivery target.

- `webhook` repeats the POST without probing.
  The `Idempotency-Key` header and JSON `effect_id` contain the same UUID
  on each attempt. The receiver must suppress duplicate effects by that
  key and return success for a delivery it already accepted.
- For `surface`, Swage checks the surface for a module
  whose delivery matches both the run ID and the effect key. A match supplies
  the receipt. Swage delivers again only if the check succeeds and finds
  no match. A failed check returns an error.

## Budget partitions

`WorkflowBudget` fields:

| Field | Type | Purpose |
|---|---|---|
| `max_agent_calls` | `Option<u32>` | Hard cap on agent call count (excluding budget-refused calls). |
| `per_route` | `BTreeMap<String, WorkflowRouteBudget>` | Per-provider-entry token ledgers. A model resolves to the provider entry named by its catalogue configuration; calls on one entry never consume another entry's allowance. |
| `max_total_tokens` | `Option<u64>` | Token ceiling of the top-level ledger: the one ledger shared by every provider route without a `per_route` entry. |
| `reserved_closing_tokens` | `Option<u64>` | Tokens held back from ordinary work for calls after wind-down. Part of, not in addition to, `max_total_tokens`. |
| `max_concurrent_agent_calls` | `Option<u32>` | Concurrent agent calls per run (default 4; 0 counts as 1). |

### Per-route budgets

Each entry in `per_route` names a provider entry and carries its own
`WorkflowRouteBudget`:

| Field | Type | Purpose |
|---|---|---|
| `max_total_tokens` | `Option<u64>` | Token ceiling for calls resolved to this provider entry. |
| `reserved_closing_tokens` | `Option<u64>` | Closing reserve for this route. Requires `max_total_tokens` on the same entry and cannot exceed it. |

Every attempt of an agent call is admitted against the ledger governing the
provider route its model resolves to. Routes without a `per_route` entry
share the top-level ledger. A declared fallback and a re-dispatch are
attempts of their own, admitted and charged as *Attempt attribution*
describes.

An explicit route ledger checks settled spend without reserving tokens per
call. If admission finds `spent >= max_total_tokens - reserved_closing_tokens`
and a closing reserve is configured, it records `wind_down`, latches
`closing_limit = spent + reserved_closing_tokens` and refuses that call with
`BudgetWindDownError`. Subsequent admissions check settled spend against
`closing_limit`. `budgetSnapshot()` reports explicit route balances without
latching their wind-down.

A route's wind-down is that route's alone: calls on other routes and on the
top-level ledger are admitted as before.

A ledger is charged the usage that providers reported for the attempts it
admitted, whether the call completed, failed or was cut short (*Attempt
attribution*). When a provider request of one of those attempts reported no
usage, the ledger adds the tokens that are known, counts the call in
`usage_unavailable_calls` and reports unknown balances. Explicit route
ledgers and a capped top-level ledger then refuse later new calls. An
uncapped top-level ledger can still admit them. The refusal throws
`AgentCallError` with a message starting `BudgetUsageUnavailableError:`.

An exhausted ledger refuses new calls with `BudgetExceededError`: once its
closing allowance is spent where it has a closing reserve, and as soon as
its ceiling is reached where it has none, since such a ledger never winds
down (*Wind-down trigger*).

Validation at `start_run` (`validate_budget`): a `per_route` key must not be
blank, and `reserved_closing_tokens` on a route requires `max_total_tokens`
on the same route and cannot exceed it. Keys are not checked against the
topic's provider entries; a key that names none is accepted and never
matches a call.

### Budget reads

| Read | Journalled | Gives |
|---|---|---|
| `await budgetSnapshot()` | yes, as a `budget` entry that replay returns | `{spent, remaining, working_remaining, closing_remaining, winding_down, per_route, usage_unavailable_calls}` |
| `budget.spent()` | no | Settled spend of the top-level ledger and every configured route ledger |
| `budget.remaining()` | no | The top-level ledger's unused allowance, the figure the snapshot gives as `remaining` |

Branch only on `budgetSnapshot()`. The two live reads show end-state values
on replay: a resumed run starts them from all the spend its journal holds,
and from any top-level wind-down recorded there, before the script has
replayed a call. They update as each agent call settles
and as the top-level ledger's wind-down begins.

- **Whose balances.** The snapshot's fields outside `per_route` are the
  top-level ledger's alone, its `spent` included. Each `per_route` entry is
  that route's `{spent, remaining, closing_remaining,
  usage_unavailable_calls}`, and the map is empty without explicit route
  budgets. Once a route has wound down, its `closing_remaining` is what its
  closing calls may still spend. Before that it is the reserve or the rest of
  `max_total_tokens`, whichever is smaller, and can be less than they will
  get: the wind-down grants the whole reserve on top of what is spent by then.
  The terminal budget record carries the same per-route shape.
- **`remaining` and wind-down.** It counts down to `max_total_tokens` until
  the top-level ledger winds down, and to its closing limit from then on. The
  reading that begins the wind-down is already on the closing side: that
  `budgetSnapshot()` returns the closing allowance in `remaining` and in
  `closing_remaining`, with `working_remaining: 0`. A working call that
  settles after the wind-down raises the closing limit by what it spent, so
  `remaining` stays where it was.
- **A route's wind-down** moves none of the top-level fields and not
  `budget.remaining()`. Its refusal is the same `BudgetWindDownError`, which
  does not say which ledger raised it: a `budgetSnapshot()` taken afterwards
  that reads `winding_down: false` shows it was a route's, and the completed
  `wind_down` entry names the ledger.
- **No figure.** `budget.remaining()` is `undefined`, and the snapshot's
  `remaining` `null`, where the run has no top-level `max_total_tokens`, or
  where the top-level ledger's usage is unavailable because an attempt it
  admitted sent a provider request that reported no usage (*Attempt
  attribution*); the snapshot counts such calls in
  `usage_unavailable_calls`. A route's unavailable usage makes that route's
  `remaining` and `closing_remaining` `null` and leaves the top-level fields
  alone.

### Two partitions

The working partition funds ordinary agent calls. The closing partition
funds calls after wind-down. The limits for each ledger are:

- Working allowance of `max_total_tokens - reserved_closing_tokens`
- Closing allowance of `reserved_closing_tokens`

### Wind-down trigger

With a closing reserve, a new agent call or `budgetSnapshot()` starts
wind-down when the top-level working allowance can no longer cover a
[per-call reservation](#token-accounting) after subtracting settled
spend and reservations for calls in progress.

- If a call triggers wind-down, it gets `BudgetWindDownError`. Read
  `result.closing_remaining` in the `wind_down` journal entry for the
  closing reserve at that point. `result.closing_limit` is `null` for
  the top-level budget. Only a [provider route](#per-route-budgets)
  records a numeric limit.
- If a snapshot triggers it, the snapshot succeeds with
  `winding_down: true`. Its `budget` entry records the change without a
  separate `wind_down` entry.

Subsequent calls use the closing reserve. A call that won’t fit after
allowing for spend and outstanding closing calls gets `BudgetExceededError`.
Size the reserve for at least one reservation calculated from the full
`max_total_tokens` or no closing call can start.

A ledger with no `reserved_closing_tokens`, or with a reserve of zero, has
no closing partition and never winds down. No `wind_down` entry is written
for it, `BudgetWindDownError` is never thrown for it, and a reading of it
never shows `winding_down: true`. Once it is exhausted, each new call on it
is refused with `BudgetExceededError` and recorded as a failed `agent_call`
entry: on the top-level ledger when a per-call reservation no longer fits
under `max_total_tokens`, and on a route's ledger when settled spend has
reached that route's `max_total_tokens`. The rule is applied to each ledger
separately. A route with no reserve of its own does not wind down on the
top-level reserve, and a route with one winds down whether or not the
top-level ledger has any.

### In-flight working calls after wind-down

Working-partition calls admitted before wind-down that settle after it
extend `closing_limit` by their actual spend. This prevents working calls
from consuming the closing allowance — their spend is added to the
ceiling, not counted against it.

Replay preserves the closing allowance even if a working call settles
before the recorded transition. For each budget, the closing limit is
the recorded working spend plus `reserved_closing_tokens`.

### Attempt attribution

A call is dispatched as one or more attempts, each listed in the dispatch
record's `attempts` with its cause (*Dispatch record*): `first`,
`provider_fallback`, `after_interruption` or `after_provider_failure`. A
budget admits and charges the attempt, not the call.

- **Ledger.** An attempt belongs to the ledger for the route its own model
  resolves to: that route's `per_route` ledger, or the top-level ledger where
  the route has none. A declared fallback on another route belongs to that
  route's ledger, and so does a re-dispatch made after the catalogue has
  moved the call's model to another route.
- **Admission.** An attempt on a ledger that has not yet admitted the call
  is admitted afresh and can be refused. A re-dispatch on the route the
  journal records for the call stands on the admission already recorded: it
  is not refused, and it does not count again towards `max_agent_calls`.
- **Partition.** An attempt is a working attempt or a closing attempt
  according to whether its ledger was winding down when the ledger admitted
  it, and it keeps that standing until it settles. A re-dispatch that stands
  on a recorded admission has that admission's partition. A working attempt
  that settles after the wind-down raises `closing_limit` by what it spent
  (*In-flight working calls after wind-down*). A closing attempt's spend
  counts against `closing_limit`. Spend is never credited to a working
  allowance the attempt did not draw on.
- **Charge.** The usage a provider reported for an attempt is charged once,
  to the ledger and partition that admitted that attempt. A later attempt
  adds to what earlier attempts were charged and replaces none of it, so a
  call served by its fallback, or by a second dispatch, still carries what
  its earlier attempts spent, each share on its own ledger.

The charge does not depend on which attempt served the call or on how the
call ended. A call that completed, failed, was cut short by the run's end,
or whose completion could not be written to the journal charges the same
tokens to the same ledgers, and a resumed run that rebuilds its ledgers from
the journal arrives at the same charges.

Usage a provider reported is known spend, whatever became of the attempt
afterwards: an attempt that reported usage and then failed, was interrupted
or gave way to a fallback is charged those tokens and leaves the ledger's
count whole. A ledger loses count only where a provider request went out
and reported no usage. It then counts that call in
`usage_unavailable_calls`, once however many of the call's requests on that
ledger went unreported, and a call with unreported requests on two ledgers
is counted on each. A request that was never sent spent nothing and is a
known zero.

A declared fallback that its ledger refuses does not turn the call's failure
into a budget error. The refusal can be an exhausted ledger or one whose usage
is unavailable. The call fails with `AgentCallError`, and the message gives
the requested model's provider failure first and the refusal after it, as it
does when the fallback model is unavailable or itself fails. No
`BudgetExceededError` or `BudgetWindDownError` reaches the script from a
fallback's admission. The refusal latches no wind-down and writes no
`wind_down` entry, and the first attempt's spend stays charged to the ledger
that admitted it. A provider's failure is the worker's own and is never
rewritten as budget exhaustion. A fallback that serves because the requested
model could not be resolved at admission is instead admitted as the call
itself: its route's ledger can throw `BudgetWindDownError` or
`BudgetExceededError`.

### Token accounting

On a capped top-level budget, each call reserves at least one token.
To estimate the reservation, divide the working allowance by
`max_agent_calls`, rounding down. If that count is omitted or zero,
use `max_concurrent_agent_calls` (default 4, minimum 1). The working
allowance is `max_total_tokens` less `reserved_closing_tokens`. After
wind-down, use the full `max_total_tokens` for the estimate.

## Durable run parking

### Threshold

One minute. A shorter timer runs as an in-process sleep.

### Parking conditions

A timer with at least one minute remaining, `hold()` or `awaitEvent()`
can park a run with other open holds and event waits. Otherwise the wait
continues in process. For every park, check all of the following.

- The script is idle and still live. No command is queued or deferred.
- No other timer is armed and no host work is in flight.
- Replay has reached every command with a recorded answer. The script
  has taken all available replies, including failures.
- Every awaited hold is open and no undelivered event matches any
  awaited kind.

Start independent calls before awaiting their results. A worker can run
alongside an open hold. Holds can settle in either order.

### How parking works

When a run parks, its state becomes `parked` and `wake_at` gives the next
wake time. A timer that arrives during parking can bring that time forward.

### Resumption

The gateway checks at startup and waits five seconds between passes.
It resumes interrupted runs and due parked runs by replaying their
journals, unless a [recorded ending](#cancellation) takes precedence.

Monitor both `parked` and `interrupted` runs. The gateway retries temporary
failures on the next pass.

- If the gateway cannot read the script version or delivery grant before
  the run changes to `running`, the state stays `parked` or `interrupted`.
- If the run changes to `running` but the gateway cannot read it back or
  prepare it to restart, it returns to `interrupted` without a terminal
  account.

If the source or script version is missing, the gateway records
`interrupted_without_resume` without changing the run’s state. Read
`run.terminal_account.ending.reason`. Returning to `running` clears the
account and its acknowledgements.

For an `interrupted` run with this ending, `workflow_run_status` reports
`ended: true` when queried by ID. Agents and scheduled checks can see
the run among unacknowledged endings. The `workflow_hold` listing omits
its holds and `GET /api/workflow-runs/{id}/standing` returns
`open_decisions: 0`.

Recording the ending leaves stored holds unchanged. The full
`GET /api/workflow-runs/{id}` response can still show `state: "open"` in
`holds` and count those entries in `hold_metrics.holds_open`. Check
`run.terminal_account` before acting on a hold. An open entry alone
doesn’t mean the run can resume.

### Timer replay on wake

A replayed timer entry in status `started` re-arms with remaining time:
`effective_ms = ms - elapsed` where `elapsed` is wall-clock time since
`started_at`. A four-hour sleep interrupted at hour three owes one hour.

### Boot recovery

When the gateway starts, every `running` and `parked` run gets an interruption
record (`detected_at`, `run_state`). The `running` runs become `interrupted`,
the parked ones stay parked, and the first resumption pass runs at once.

## Run events and the wake gate

### Event posting

`postEvent(kind, payload?)` appends to this run’s queue and returns
`{seq, kind, payload, source}`. The payload defaults to `null` in
JavaScript. Include `payload` explicitly when posting over HTTP.

Swage trims the kind. Use two or more non-empty segments separated by
`.`, `:` or `/`. Each segment accepts ASCII letters, digits, `_` and
`-`. For example, `worker.report` is valid. A single segment such as
`worker-report`, an empty segment or any other character raises
`RunEventError`.

A replayed post returns the recorded event without posting it again.
Use `seq` to order events and `source` for attribution. The same kind
validation applies to events posted from an agent
worker through `workflow_control` with `run_event_post`. Pass `{action: "post_event", run_id, kind,
payload}` with the target run UUID. The tool reaches only runs in the calling
session’s topic. A run outside it appears absent.

`workflow_question` can post on the person’s behalf in any topic through
`POST /api/workflow-runs/{id}/events`. It cannot post to a run that
originates in the caller’s own work. See
[Answering a workflow run](agents-and-permissions.md#answering-a-workflow-run)
for the conditions that return 409.

Posting an external event makes a parked run due as soon as the event
is stored. `wake_provisioned: true` means the run
was parked. It says nothing about delivery. Even an unrelated event can
wake a run. Only a matching kind resolves `awaitEvent`.

### Decision questions

A script can put a question to the person, or to an agent answering for them,
as a pair of events. The run's page shows it under *Decisions* beside the
[holds](#decision-holds), and choosing an option there posts the answer. The
script posts `decision.needed`:

```js
await postEvent("decision.needed", {
  stage: "triage",            // optional: where in the work it arose
  nonce: "triage-1",          // a new one for every question
  content: { findings: [{ severity: "severe", summary: "…" }] },
  options: ["land", "fix", "park"],
});
```

It then waits for `decision.answer`, whose payload echoes the nonce:

```json
{
  "nonce": "triage-1",
  "verdict": "land",
  "note": "optional text",
  "dispositions": [
    { "finding": 0, "disposition": "accept-with-note", "note": "Known and small." }
  ]
}
```

Only a `decision.needed` the script itself posted, with a nonce and at least
one option, counts as a question. It is answered once a later `await_event`
entry records a `decision.answer` with its nonce, an offered verdict and, if
there is a note, text. An optional field given as null is one left out.
`workflow_inspect` gives each open question a `question_id`, with its
`asks`, `verdicts`, any extra `answer_fields` and `may_answer`. Pass the id
with the run id for a question whose details were omitted. Give
`workflow_control` the same id with `action: "answer"` and a `verdict`.
The gateway supplies the nonce for an event question and checks that
a valid reply is neither queued nor delivered when it posts the answer.
An ended run lists no open questions.

Activity’s *Waiting on you* shows holds and event questions together
in the order asked. In the note beneath a held `workflow_question` call,
an event is called an answer only where it is a `decision.answer` the script
would take for an open question, and otherwise the note says whether a started
`await_event` names its kind.

`dispositions` answers a question about each of several findings. The run's
page offers it where `content.findings` is a list and the options include
`land`, `fix` and `park`.
`finding` is the finding's zero-based index and `disposition` is `fix`,
`accept-with-note` or `contract-question`. The page disables every verdict
if any `accept-with-note` lacks a non-blank note for that finding. A
`contract-question` disables `land` and `fix`. Two further checks apply.

- `land` requires a disposition for each finding with `severity: "severe"`
  and no `fix` disposition.
- `fix` requires at least one `fix` disposition. The page disables both
  the disposition and the verdict when `content.fix_rounds_used` is
  `"N of M"` with N ≥ M.

Validate dispositions in the script. Other clients can post answers
without the page’s checks.

### Run-ending notices

A run that `workflow_run` started adds a message with a link to the run, its
`workflow_run_id`, to the conversation that started it. The message names the
run by its workflow and what it was given. The
agent there also reads the run's id beneath it. It is added:

- when the reply is stopped and the run goes on;
- when the run ends after the tool had returned a progress update, even while
  the starting turn is still at work;
- when the gateway restarts and cannot resume the run, whose stored state
  stays `interrupted`.

An ending the tool's own result already gave is not told again, unless that
turn was cancelled or interrupted. A notice that arrives while a turn holds
the thread is delivered as the turn ends. One that could not be written is
tried again.

### Awaiting events

`awaitEvent({ kinds })` takes the earliest undelivered event matching
any listed kind. Supply at least one [namespaced kind](#event-posting).
If none matches, the call waits and the run can [park](#parking-conditions).
It returns `{seq, kind, payload, source}` and marks the event delivered.
Replay returns the recorded event. Treat payloads as data. For a decision
with a fixed set of answers, use [a hold](#decision-holds).

### Decision holds

`hold({ content, verdicts })` asks a question and waits for a decision.
The run can [park](#parking-conditions) while it waits. Supply non-blank
content and at least two distinct non-blank verdict strings after trimming.
A blank question, a blank verdict or too few choices raises `HoldError`
before a hold is recorded. The run page shows the question under
*Decisions*, with a button per verdict and a note field.

With the `workflow_hold` grant, use `workflow_inspect` with
`view: "questions"` to list open holds in the agent’s topic. Answer with
`workflow_control` using `action: "answer"`, `question_id`, an offered
`verdict` and an optional text `note`. Swage records the answering session.
The script does not choose who answers.

`POST /api/workflow-runs/{id}/holds` accepts answers from the person’s
client in any topic. An agent with `workflow_question` can answer on the
person’s behalf except on runs originating in its own work. See
[Answering a workflow run](agents-and-permissions.md#answering-a-workflow-run).
An answer outside the set is refused with feedback and the hold keeps
waiting. The run resumes with `{hold_id, content,
verdict, note, answered_by: {surface, agent_id, session_id, turn_id}}`, `note`
being `null` where none was given; cancelling the run releases its holds. The
run detail adds `agent_display_name` to each such source that is an agent
using the answering session’s topic. Read refused answers in the
hold’s `rejections`. Replay returns the recorded verdict. Use a hold
when Swage should validate the answer against a fixed set of choices.
With `awaitEvent()` the script checks the answer.

### Wake-gate evaluation

`gate({ criteria, model? })` returns `{wake, reasoning, events, read_up_to_seq}`.
With no pending events, `wake` is false, `reasoning` is `"no pending events"`,
`events` is empty and `read_up_to_seq` is zero. No model is called.

Otherwise the gate asks the named model in the run’s catalogue, or the
Light work model there if no name is given. Without either it uses the
inherited conversation model in its original catalogue, or the run’s
Default if no conversation started it. An unavailable model or failed
request raises `RunEventError`. An unparseable reply gives `wake: true`.

The model request allows 500 output tokens outside the run’s agent-call
budget. Replay returns the recorded verdict.

### Event delivery

`deliverEvents` stamps pending events as delivered. Journalled, idempotent. A
sequence that is not a non-negative safe integer rejects the promise with
an `Error` whose `message` starts with `RunEventError:`.

## Worker session continuity

`AgentSessionRef { session_id: Uuid, thread_id: Uuid }` is the
continuation token.

Pass a finished `agentStart()` handle's `.session` as the `session` option of
the next `agent()` or `agentStart()` call; that call continues the worker's
session and thread. The session must have been created by this run; any other
is refused with `AgentCallError`, as is a continued call that names a `model`
or a `role` that resolves to a model, or `tools` or `skills` other than the
worker's. A known role without a model leaves the worker's model in place.
Supplying `cwd` or `isolation` on a continued call raises
`WorkerPlacementError`. The original settings persist through parking and
replay. See [Defaults header](#defaults-header).

## Cancellation

Send `POST /api/workflow-runs/{id}/cancel` with no body. Check the
returned `WorkflowRun`.

- `running` means the stop was accepted. Refetch
  `GET /api/workflow-runs/{id}` until `run.state` settles. If the
  connection drops, check the state before retrying. Cancellation can
  still complete.
- A parked or interrupted run returns `cancelled` with its terminal
  account. Open calls and provider rounds end and the run cannot wake.
- A terminal run returns unchanged.
- HTTP 409 means the run woke or resumed first, or Swage couldn’t find
  an active execution to stop. Refetch before deciding whether to retry.
  If Swage cannot record the client’s request, it returns a server error.

A stop during launch, execution or parking ends the run as `cancelled`.
Look for `cancellation_requested` in the audit trail. If the script has
already returned or thrown while workers are finishing, a stop halts the
remaining work and preserves the script’s outcome. The audit event is
`drain_stop_requested`.

A run can stay `running` while Swage retries saving the ending. On
recovery, `ending_reached` preserves that outcome without replay.
Otherwise either recorded stop ends the run as `cancelled`. A failed
initial launch ends as `failed` and the script won’t run later.

Cancelling a parent also stops its child. The parent waits for a parked
or interrupted child to end. A running child may finish stopping after
the parent. A child won’t resume if its parent has stopped, ended, recorded
an ending or lost the script it needs to resume.

## Failure attribution and handover records

When a run fails, a handover record preserves diagnostic context for the
next handler.

### Handover shape

`WorkflowRunHandover`, tagged by
`classification`, is `run.handover` on `GET /api/workflow-runs/{id}` and on
every run wire record; it is null for a run that did not fail. The full
form:

```json
{
  "classification": "interrupted",
  "failure": "Agent call {id} failed: {error}",
  "failed_call": {
    "journal_entry_id": "...",
    "seq": 0,
    "kind": "agent_call",
    "label": "...",
    "error": "..."
  },
  "last_journal_seq": 0,
  "events_delivered_to_failed_call": 0,
  "events_pending": 0,
  "events": []
}
```

Each of `events` is `{ id, seq, kind, journal_entry_id, delivery }`, where
`delivery` is `"delivered_to_failed_call"` (delivered between the previous
agent call and the failed one) or `"pending"` (not yet delivered).
`last_journal_seq` is the highest `seq` at failure among the entries a
replay repeats; the `terminal_budget` entry, which can carry a higher one,
is not counted.

### Classification values

| Classification | Condition | Fields |
|---|---|---|
| `interrupted` | The failed agent call was identified and its journal entry read back. | `failure`, `failed_call`, `last_journal_seq`, the event counts, `events` |
| `author_error` | No call is attributable and the terminal error is a pre-spawn author error. | `failure` |
| `interrupted_unattributed` | No call is attributable and the error is not an author error. | `failure`, `terminal_error` (nullable) |
| `reconstruction_failed` | The call was identified but its journal entry could not be read back. | `failure`, `failed_call` as `{ journal_entry_id, seq }` only, `terminal_error` (nullable) |

### Locating the failed call

The run detail's `journal` lists every entry with its `id` and `seq`. The
entry whose `id` is `failed_call.journal_entry_id` (its `seq` is
`failed_call.seq`) is the failed `agent_call`; its call detail (see
[Run detail](#run-detail)) holds the dispatch, attempts and settlement. A
`reconstruction_failed` handover carries the same two keys, so the entry
can still be looked up even though the gateway could not read it back.

## Concurrency control

| Mechanism | Scope | Default |
|---|---|---|
| Active-run cap | Top-level starts | 4 (soft — bypassed by child runs and resumptions) |
| Concurrent agent calls | Per-run | `max_concurrent_agent_calls` (default 4; 0 counts as 1) |
| Agent-call cap | Per-run lifetime | `max_agent_calls` (none unless set) |

## Run detail

The run detail (`WorkflowRunDetailResponse`) carries the run record, the full
journal, and wake metrics. Each `agent_call` journal entry carries a
`WorkflowAgentCallDetail` with the fields below, as `agent_call`. It is null
for a call refused at admission that no earlier attempt ran: `status`
`failed`, `request.admission_refused` true, the reason in `error_message`, and
no place in the worker partition.

### Dispatch record

`WorkflowAgentCallDispatch` is written before any provider work begins, so
a worker that dies mid-run still leaves evidence of the call it was serving.

| Field | Type | Notes |
|---|---|---|
| `prompt` | `String` | The prompt the call was dispatched with. |
| `agent_definition_id` | `Option<String>` | The agent definition used. |
| `requested_model` | `Option<String>` | The model the call named, before the turn resolved it. |
| `requested_effort` | `Option<Effort>` | The effort the call named, before the turn resolved it. |
| `placement` | `Option<WorkflowWorkerPlacementRecord>` | Where the worker runs (`path`, `can_write`), once provisioned. |
| `grants` | `Option<Vec<String>>` | Requested tool names intersected with any inherited workflow tool list. `None` means neither supplied a list. Turn permission checks run separately. |
| `attempts` | `Vec<WorkflowAgentCallResolution>` | Opened attempts, oldest first, with cause and opening time. The `model`, `effort`, `session_id`, `thread_id` and `turn_id` fields are optional and can be empty on an unresolved attempt. A resolved attempt has no `effort` when its turn omitted the control. Re-dispatch after interruption opens another attempt. |

The dispatch record is written (`record_workflow_call_dispatch`) once the
call has been resolved and admitted, before its worker starts. A call
refused before that point — by the effort floor
(`check_agent_effort_floor`), for example — has no dispatch record.

### Provider rounds

`provider_rounds` on the call detail is the sequence of provider request
rounds this call's turn ran, oldest first. Each `WorkflowProviderRound`:

| Field | Type | Notes |
|---|---|---|
| `attempt` | `u32` | Which attempt of the call ran this round, counting from 1. |
| `round` | `u32` | The round within this attempt. |
| `started_at` | `DateTime<Utc>` | When the request went to the provider. |
| `completed_at` | `Option<DateTime<Utc>>` | When the round was settled: response, failure or interruption. `None` for outstanding rounds. |
| `outcome` | `WorkflowProviderRoundOutcome` | What came back. |

`WorkflowProviderRoundOutcome` variants:

| Variant | Meaning |
|---|---|
| `outstanding` | The request is in flight — no response has arrived. |
| `responded { tool_calls }` | A response arrived; `tool_calls` is the number of tool calls (zero when the model answered). |
| `failed { message }` | The provider request failed. |
| `interrupted` | The request went out but nothing can answer it any more — the attempt stopped. Distinct from `outstanding`. The round's end time is when that became true. |

`provider_rounds` is `None` on the live entry event (sent as the entry
settles); the run detail always carries them. An absent round record is
never read as a call that made no provider request.

### Usage

`WorkflowCallUsage` is a tagged enum on the `availability` field:

| Variant | Fields | Meaning |
|---|---|---|
| `known` | `input_tokens`, `output_tokens` | The provider reported token counts. |
| `recorded_spend` | `tokens`, `incomplete` | Recorded input and output tokens combined, summed over every attempt of the call. |
| `unavailable` | `reason` | Usage is not known. |

A failed or cut-short call reads one of three ways, and each is a different
fact:

- `recorded_spend` with `incomplete: false`: `tokens` is the call's whole
  spend. `tokens: 0` here is a known zero, a call that made no provider
  request or whose provider reported none spent, and is not an absent
  record.
- `recorded_spend` with `incomplete: true`: part of the spend is known and
  part went unreported, because a provider request in one of the call's
  attempts or rounds reported no usage. `tokens` is a lower bound.
- `unavailable` with reason `call_did_not_settle`: nothing of the spend was
  recorded. It is never read as zero.

`usage` is the call's own figure, over all its attempts. The ledgers are
charged by attempt (*Attempt attribution*): each ledger is charged the part
of `tokens` that the attempts it admitted reported, and counts the call in
`usage_unavailable_calls` where one of those attempts sent a request that
reported none. On a call whose attempts were admitted by different ledgers,
no one ledger is charged the whole of `tokens`.

`WorkflowUsageUnavailableReason` values: `provider_reported_no_usage` (the
turn completed without token counts from the provider) and
`call_did_not_settle` (the call has not completed and has no recorded usage;
an `outstanding` termination says it is still running).

### Termination

`WorkflowWorkerTermination` is a tagged enum on the `termination` field:

| Variant | Meaning |
|---|---|
| `outstanding` | The worker is still working. |
| `settled` | The worker completed successfully. |
| `failed { message }` | The worker's own work failed. |
| `cut_short { cause, detail }` | The run ended while this worker was still working. `detail` (optional) carries the settling error written over the worker when the terminal account has one to preserve. |
| `unsettled` | An earlier attempt ran and its re-dispatch was refused, the reason in `error_message`. An unfinished call of a run that could not resume still reads `outstanding` here, and `unsettled` in the terminal account. |

`WorkflowCutShortCause` values: `run_cancelled`, `run_returned`,
`run_failed`, `run_wound_down`.

### Liveness

`WorkflowWorkerLiveness` on the call detail:

| Field | Type | Notes |
|---|---|---|
| `started_at` | `DateTime<Utc>` | The original start time of the journal entry, retained when unfinished work runs again. |
| `first_evidence_at` | `Option<DateTime<Utc>>` | When the worker's first `token` or `tool_start` event arrived; no other provider event sets it. `None` if the worker settled with neither (e.g. cut short before a response). |

Liveness stamps are persisted at settlement and appear on the live run
surface during execution.

### Worktree completion

`WorkflowWorktreeCompletion` on the call detail and the `agent_call`
journal result:

| Field | Type | Notes |
|---|---|---|
| `base_commit` | `String` | The commit the isolated worktree was cut from. |
| `tip_commit` | `String` | The commit at the worktree's HEAD when the worker settled. |
| `changed` | `bool` | Whether the worktree differs from `base_commit`: HEAD moved, or `git status --porcelain --untracked-files=all` reports uncommitted or untracked files. A changed worktree is kept. |
| `removed` | `bool` | Whether the worktree was cleaned up after settlement. |

Only a successful isolated call records worktree completion.

## Terminal account

Read `run.terminal_account` for the ending, worker outcomes and surviving
work. A `WorkflowRunTerminalAccount` has `ending`, `workers`,
`partial_results?`, `settled_at` and `cancellation?` (`{source, session_id,
actor, requested_at}`). Only `interrupted_without_resume` can have an
account in a non-terminal state.

### Ending

`WorkflowRunEnding` is a tagged enum. Every ending path names itself, so
no reader infers a run's end from silence or the absence of a result:

| Variant | Meaning |
|---|---|
| `returned` | The script returned its result. |
| `threw { error }` | The script threw, or the engine failed the run. |
| `author_error { error }` | The run failed on a pre-spawn author error (`UnknownAgentOptionError`, `AgentRequiredError`, `InvalidAgentOptionError`, `InvalidAgentPromptError`, `InvalidAgentSchemaError`, `WorkflowReferenceError`, `WorkflowArgumentsError`); `error` is that error's first line. |
| `cancelled` | Stopped from outside; the account's `cancellation.source` is `API request`, `agent request` (with `actor`), `topic deletion`, `turn graph step ended` or `parent run cancelled`. |
| `wound_down { error }` | The working token allowance ran out and the run ended under wind-down. |
| `interrupted_without_resume { reason }` | The gateway died with the run in flight and the run could not be resumed. `reason` says why the resume was refused. |

### Worker partition

`WorkflowWorkerPartition` sorts every worker the run dispatched into
exactly one list:

| List | Standing |
|---|---|
| `done` | The worker settled successfully. |
| `failed` | The worker's own work failed. |
| `cut_short` | The run's ending stopped the worker while it was still working. |
| `unsettled` | The run's end left no process alive to settle it, or its re-dispatch was refused. |

Each `WorkflowWorkerAccount` entry carries:

| Field | Type | Notes |
|---|---|---|
| `journal_entry_id` | `Uuid` | The journal entry for this worker's call. |
| `seq` | `u64` | Journal sequence number. |
| `label` | `Option<String>` | The call's label, when one was given. |
| `agent_definition_id` | `Option<String>` | The agent definition used. |
| `placement` | `Option<String>` | The directory the worker ran in — kept on disk when the run did not return, so its work is still there. |
| `worktree` | `Option<WorkflowWorktreeCompletion>` | Final Git state, present for a successful isolated call with a recorded completion. |
| `termination` | `Option<WorkflowWorkerTermination>` | How the worker stopped. Absent for a worker that settled on its own account. |
| `redispatch_causes` | `Vec<WorkflowAttemptCause>` | Interruption and recorded-provider-failure redispatches. |

Each cause object uses the `cause` tag. `after_interruption` marks replay
after an interrupted attempt. `after_provider_failure` carries `failure`.
The dispatch record's `attempts` also includes `first` and
`provider_fallback` (with `primary_failure`).

### Partial results

`WorkflowPartialResults` is present exactly when the run ended without
its script returning and at least one worker's output was recovered; a
failed or cancelled run with nothing recovered carries none. It surfaces the completed workers' output as
recoverable work — never the run's result — with a `reason` saying what
stopped the run from producing one.

Each `WorkflowPartialResult` carries:

| Field | Type | Notes |
|---|---|---|
| `journal_entry_id` | `Uuid` | The journal entry for this worker. |
| `seq` | `u64` | Journal sequence number. |
| `label` | `Option<String>` | The call's label. |
| `output` | `Value` | The completed worker's output. |
| `placement` | `Option<String>` | Where the work was done, still on disk. |

### Where the account is read

Three surfaces expose the terminal account:

1. **Every `WorkflowRun`** — `terminal_account`, in `GET
   /api/workflow-runs/{id}`, a topic's list of runs and the answer to a
   cancellation.
2. **Run view** — `/workflow-runs/{id}` shows the ending, worker outcomes,
   partial results and agent calls. Fetch the run detail for the full journal.
3. **`workflow_inspect` with `view: "ending"`** reads the terminal account
   by `run_id`. The `workflow_run_account` grant sees the session's topic.
   With `any_topic: true` the `workflow` grant reaches any run and includes
   `final_output`. Before the account is recorded, `ended` is false and
   `workers` contains the available journal entries with agent-call detail.

### Worker directory retention

If the run ends without returning, the directories named in its account
survive gateway restarts. After a successful return Swage reclaims
managed worktrees but leaves changed isolated worktrees on disk.
A cancellation that returns 409 does not change which directories survive.

## Carried workflows

Read `carrying_skill` on a `WorkflowScript` to identify its skill.
A carried workflow is immutable. Save a same-named workflow in the topic
to override it.

A skill carries every `<skill>/workflows/*.js` beside its `SKILL.md`, named by
file stem. For a copy under `skills/<skill>/`, use the directory name for
`skill_activate` and the file stem for `workflow_run`, even if `meta.name`
differs. For example, the 0.4.0 `shakedown` workflows are `driver-wave`
and `judgement-wave`. Use
`GET /api/topics/{id}/workflow-scripts` to find the copy’s ID. Shipped and
locally installed copies have different workflow IDs even in the same topic.

Invalid metadata leaves a file out, with an `excluded` audit event on
`workflow_script` (`topic_id`, `skill`, `workflow`, `error`). The first carrier
in skill precedence order shadows later ones of the same name. Of the
shipped skills, only research carries one, `research-sweep`. A session
can use saved scripts in its topic and workflows carried by every skill
available to its topic and agent, even before activation. Switching off a
skill removes its workflows from listing and launch. `research` and
`workflow-authoring` ship on and `email` off. Change them in Settings →
Skills or with the `skill` tool’s `switch_skill`. Use `workflow_scripts` with `action: "list"` for
available names and `workflow_run` to start a workflow by `name`. When
starting a carried workflow, Swage tries to activate its skill in the
calling session. The result’s `activated_skill` names a newly activated
skill. It is null if the skill was already active or activation failed.
A failed activation is logged and the run goes on.

### Running a research sweep

Start the carried workflow with `workflow_run`:

```json
{ "name": "research-sweep", "args": { "subject": "…", "purpose": "…", "maxSources": 8 } }
```

- `subject` — what to research, as the user phrased it.
- `purpose` — what the findings must serve; the synthesis is judged
  against this.
- `maxSources` — optional target source count (default 8). The sweep
  attempts every source in the plan, even if it exceeds that count.

The sweep adds observations to the topic’s knowledge base and may add,
supersede or retire orientation cards and flag duplicate or superseded
material. It keeps source observations. Read `run.final_output` for
`gathered`, `failed_sources`, `organised`, `findings` and `withheld_claims`.
Each finding includes `claim`, `citation_id`, `quote`, `observation_id`
and `source` (possibly `null`). If nothing was gathered, the run fails.
