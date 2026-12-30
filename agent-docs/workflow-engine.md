---
description: Run lifecycle, journal/replay, budget partitions (including per-route), run detail (dispatch, provider rounds, usage, liveness, worktree completion, termination), terminal account (ending, worker partition, partial results, retention), parking, wake gate, worker sessions, cancellation, failure handover, and carried workflows
---

# Workflow engine

Each workflow run evaluates its script in a separate V8 isolate
(`swage-isolate`). The gateway journals calls to the host so an interrupted
or parked run can replay them.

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
| `GET`, `POST /api/topics/{id}/workflow-scripts` | `POST`: `{name, description, source}` | GET lists saved and carried workflows in `scripts`. POST returns the new script. A name is 1 to 64 ASCII letters, digits, `-` and `_`, unique in the topic |
| `GET`, `PUT /api/workflow-scripts/{id}` | `PUT`: the fields to change | The script with its `source` |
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
returns `WorkflowEngineError::Terminated` and the gateway records
`heap_limit`, `buffer_limit` or `time_limit` as the reason in an
`engine_terminated` audit event.

### Meta header

A script may open with `export const meta = { ... };` to declare portable
metadata. Fields: `name` (string), `description` (string), `task` (string —
opaque identity grouping runs of the same task), `argumentSchema` (JSON Schema
governing the workflow's arguments). Every start validates its arguments
against the schema with `check_workflow_arguments` before its call is
journalled: named starts of saved or carried workflows, inline starts (the
inline source's own `argumentSchema`, `workflow/start.rs`), children started
by `workflow(name, args)` (`workflow/child_run.rs`) and turn-graph steps. On
an update (`update_workflow_script`) the header is read only when the update
carries `source`; its `description` then overrides the supplied one. The
header is parsed at save time and never exposed to the caged runtime. Its
values are JSON: a `name`, `description` or `task` not in double quotes is
dropped without an error, and an `argumentSchema` or `modelRoles` that is not
strict JSON refuses the save or start (`invalid workflow meta <key>: …`).

### Worker model roles

`meta.modelRoles` maps a role name to a `ModelRole`
(`swage-workflow/src/model_role.rs`, unknown fields refused), every field
optional: `defaultModel` (Settings catalogue key or unique alias), `lightWork`
(the role takes the Light work model), `overrideFrom` (RFC 6901 JSON Pointer
into the original arguments) and `when` (JSON Schema matched against the
original arguments; omitted means every run).

Read the script’s `overrideFrom` paths before setting arguments. The
shipped `research-sweep` declares no model roles and passes no model to
its workers. It ignores `args.models`.

Before the script runs, `capture_models` (`workflow/staffing.rs`) skips each
role whose `when` does not match, takes the value at `overrideFrom` when
present (it must be a non-blank string, or the start is refused) and
`defaultModel` otherwise, and resolves it against the catalogue
(`resolve_requested_turn_model`; catalogue keys before unique aliases). A
named model that does not resolve refuses the start with
"model role '<name>': <reason>". Where neither names one, a `lightWork` role
takes the run catalogue's Light work model if it offers one, and any other
role takes none, so its work runs where a call naming no model does.
Resolved keys are stored in the run's `models.roles` (`null` for a role with
none), and the vendor family of the model each role runs on, where its name
shows one, in `models.role_families`; both stand apart from the arguments and
are reused on resume. Each child run captures its own roles.

A run a conversation starts (`workflow_run`, through `conversation_run_models`
in `workflow/launcher.rs`) and a saved graph workflow run for a
conversation's turn take their models by two rules:

- **A model that is named is read in its namer's catalogue.** Every model
  the run names (a role, a gate's `model`, a call's `model`, a held
  worker's `model` or `workerModel(role)`, and a declared `fallbackModel`,
  whichever catalogue the primary came from) is read in the catalogue of the
  conversation that started the run, recorded as `models.catalogue_scope`.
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
  with the scope it came from as `models.inherited_scope` and the provider
  and model id it named as `models.inherited_model`, and is sent to that
  scope's endpoint. Where that scope no longer offers it as that model
  (switched off, removed, or the key now naming another model), the start,
  the worker or the gate is refused by the model's name (in the run's
  failure, for a worker) before any other refusal, even where it was the
  last model offered, and including when the model is withdrawn while the
  run waits. A step run whose turn model is not the conversation's model
  takes the turn's model from the conversation's own catalogue.

A run no conversation started reads the models it names in its topic's
workflow catalogue (`models.catalogue_scope` with no agent), whichever agent a
call is addressed to, and work naming none runs on that catalogue's Default. A
new call, or held worker opening, settles its model in `choose_worker_model`
(`workflow/agent_call.rs`), which records who chose it (`WorkerModelChoice`)
where the choice is made; the choice names the catalogue the model is read in
and the source the worker's turn records (`request`, `light_work`,
`conversation`, `configured_default`). The journal records the choice beside
the request (`model_choice`, outside the request's hash), so a replayed call
or held worker opening reads its names again in the catalogues it read them in
(`held_worker_catalogues`) whatever its agent's settings say by then. Every
worker's session records the model it opened on as its selection
(`selected_model_id`), whoever chose it, so a held worker's later `send()` and
a call continuing its `session` run on that model whatever its task, its
agent's definition or the configured default would choose by then. A worker
created on a catalogue other than its own records that scope in its session
metadata (`model_catalogue_scope`), so its continued turns, delegations and
workflows read its model, and that model's endpoint, from there. A worker also
records the provider and model id its key named (`worker_model`; a held
worker's opening journals it as `opened_on`, for the first turn). Once that
key is switched off, gone, or names another model, a continued turn is refused
by the model's name, and so is work the worker delegates that would run on
that model. Delegated work whose task or agent names a model, or that is
marked light where a Light work model is chosen, runs on that model and is not
refused. A delegation that would run on a model from the target agent's own
catalogue is refused with "No model is offered for …" first where every model
of that catalogue is switched off (`ensure_any_model_offered`,
`turn/delegation.rs`). A worker on its fallback records the fallback's scope and model while that turn runs.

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

What a role is set up on and what answered its calls are kept apart. The
captured bindings above are the first. The second is built in the script's
own memory from each call's result: `AgentCallResult` carries `served_model`
and `served_family` (`ModelFamily::from_model_id` over the turn's effective
model id, in `workflow/agent_call.rs`), `host_calls.rs` returns them to the
shim as `answered_by: { model, family }`, and the role prelude in
`swage-workflow/src/engine.rs` tallies them for each call made with `role`.
Nothing is stored: a resumed run executes the script again against the
journalled result of every call, which holds both fields, so the tally is
rebuilt identically. A journal entry written before `served_family` existed
reads as a family that is not known.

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
- `isModelFamily(word)` is `true` for a string naming a family
  (`ModelFamily::names`, passed in `RoleModels.family_names` from
  `workflow/engine_supervision.rs`).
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
| `deliver(payload, options?)` | `Promise<EffectReceipt>` | Delivery effect. Only present where the script has a `delivery_grant` (`CreateWorkflowScriptRequest`, `UpdateWorkflowScriptRequest`: an array of targets, each with `kind` `webhook` (`url`, optional `secret_ref`) or `surface` (`surface_id`, a surface in the run's topic), and a `name`). `payload` is `{content: string, metadata?: Value}`; `options` is `{target?: string}`, the `name` of a granted target, defaulting to the first granted `webhook` target. A target not granted rejects with `DeliveryNotGrantedError` (`workflow_delivery::capability_from_grant`). Resolves to `{delivered: bool, target: string, effect_seq: number}`, `target` being the kind, `webhook` or `surface`. |
| `postEvent(kind, payload?)` | `Promise<Value>` | Appends to the run's durable pending-event queue and resolves to the stored event `{ seq, kind, payload, source }`. `kind` is any namespaced name — two or more non-empty segments joined by `.`, `:` or `/`, each made of ASCII letters, digits, `_` and `-` (`worker.report`, `decision.needed`); a bare word such as `escalation` is refused with `RunEventError`, and so is `worker-report`, which is one segment. |
| `awaitEvent({ kinds })` | `Promise<Value>` | Parks the run until an undelivered event whose `kind` is in `kinds` (each namespaced) arrives, and resolves to the earliest such event in the same `{ seq, kind, payload, source }` shape, marking it delivered. Replay returns the recorded event. |
| `hold({ content, verdicts })` | `Promise<{ hold_id, content, verdict, note, answered_by }>` | Parks the run on a decision: `content` is the question, `verdicts` the accepted answers (at least two distinct strings, or the raise is refused). Resolves with the chosen verdict once the hold is answered; see [Decision holds](#decision-holds). |
| `gate({ criteria, model? })` | `Promise<Value>` | Evaluate pending events against a non-blank `criteria` string, optionally overriding the model. Missing or blank criteria raise `RunEventError` without a journal entry. An existing entry still replays. |
| `deliverEvents(upToSeq)` | `Promise<{ delivered }>` | Stamps pending events as delivered up to a sequence number. `{ up_to_seq: n }` is the same; `{ event_seq: n }` stamps that one alone. |
| `parallel(thunks)` | `Promise<Array>` | `Promise.all` in which a thunk that throws, a budget refusal or the script's own error included, collapses its slot to `null` and logs why. A pre-spawn author error propagates and fails the run. |
| `pipeline(items, ...stages)` | `Promise<Array>` | Per-item stage chain, each called as `stage(previous, item, index)` (`previous` is the item for the first); a stage that throws collapses that item to `null` there and logs why. A pre-spawn author error propagates and fails the run. |
| `budgetSnapshot()` | `Promise<Value>` | Journalled budget reading, the one safe to branch on. Returns `{spent, remaining, working_remaining, closing_remaining, winding_down, per_route, usage_unavailable_calls}`. See [Budget reads](#budget-reads). Await it before reading a field: `(await budgetSnapshot()).remaining`; a field read off the unawaited promise is `undefined`. |
| `workerPlacements()` | `Promise<{paths: string[]}>` | Journalled list of isolated worktree paths from completed placement entries for this run. |
| `capturedSources()` | `Promise<{sources: Array<{url, observation_id}>}>` | Journalled list of captured URLs and their observation ids for this run's agent calls. Only present where the script has `captured_sources_grant` (see [Composition bounds](#composition-bounds)). |
| `budget.spent()` | `number` | Synchronous, not journalled — NOT safe for branching. See [Budget reads](#budget-reads). |
| `budget.remaining()` | `number \| undefined` | The top-level ledger's unused allowance, or `undefined` where there is no figure. Synchronous, not journalled — NOT safe for branching. See [Budget reads](#budget-reads). |
| `log(message)` | — | Records via `host.record("log", ...)`. `console.log/warn/error` alias this. |
| `phase(title)` | — | Records via `host.record("phase", ...)`. |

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

`agent()` and `agentStart()` accept `minEffort`, the least effort the call
accepts being served at, in the `effort` vocabulary. It is no option of
`session()` or `send()`; a floor in the `defaults` header does hold for a held
worker's turns. Before the call's worker exists, `check_agent_effort_floor`
(`crates/swage-gateway/src/workflow/agent_call.rs`) takes the call's effort
(`requested_effort`: the call's `effort`, else a continued session's recorded
effort, else the model's `default_effort_in_force`, its own `default_effort`
or else its listing's), resolves it against the model it would run on, and
fails the call with `EffortFloorError`, naming the shortfall, in four cases:
the level the model would serve (the requested level, or what it clamps to) is
below the floor, whether or not it was clamped; no effort is found; the model
is served no effort control; or its control is a switch and the floor is above
`off`. The refusal is journalled with the call and no provider request is
made. A call served by its declared `fallbackModel` is not checked against the
floor.

The clamp is `resolve_effort`'s (`crates/swage-core/src/effort.rs`): a level
the model lacks becomes the nearest supported level below it, or the lowest
supported level when none is below it. `off` is never that level. It is
served only to a call that requests `off`, on a model that can switch
reasoning off; requested of a model that cannot, it clamps to the model's
lowest level.

A script's author reads the catalogue with the `model_list` tool
(`crates/swage-gateway/src/tool/model_list.rs`), which reads the calling
agent's own catalogue. It returns each model's `id`, provider `model` name,
`aliases` where it has any and vendor `family` (`claude`, `gpt` or `gemini`)
where the name matches one, with `effort_levels`, the levels the model serves
as asked, lowest first and including `off` where the model can switch
reasoning off; empty where it takes no effort setting, and with
`effort_switches_reasoning: true` for a switch. Its `conversation_model`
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
and fails the run — it is never swallowed as a `null` worker slot.

### Composition bounds

`ScriptCapabilities { delivery: bool, composition: bool, captured_sources:
bool }`. `composition` is true for every run without a parent run, however it
was started, and false for a child run. Child runs receive separate copies of
the parent's budget settings. `workflow(name, args)` waits while the child is
`running`, `parked` or `interrupted` and returns its output on completion; a
child that ends any other way rejects the call with
`WorkflowCompositionError`. The parent's `workflow_call` entry records that
error as `failed`, so a replay hears it again. A replaying parent takes up an
interrupted child through `resumption::resume_record`, as the wake pass would,
and ends one owed an ending (see Cancellation) rather than waiting on it; a
child that cannot be resumed rejects the call. `delivery` is true where the
saved script has a `delivery_grant`: never for inline source, a workflow a
skill carries, or a script saved from a conversation. `captured_sources` is
true where the script was saved with `captured_sources_grant: true`
(`CreateWorkflowScriptRequest`, `UpdateWorkflowScriptRequest`; default false)
or is a shipped workflow that declares it; false for inline source.

## Journal and replay

Every host call that could produce a different result on replay is
journalled as a write-ahead intent, except the live reads `budget.spent()`
and `budget.remaining()` (see [Budget reads](#budget-reads)):

1. **Intent** — `create_workflow_journal_intent` creates a row in status
   `started`.
2. **Settlement** — `complete_workflow_journal_entry` (status `completed`
   with result) or `fail_workflow_journal_entry` (status `failed` with
   error).

Calls refused at admission (budget exceeded) use
`create_failed_workflow_journal_entry` — a single atomic write in status
`failed`.

### Sequence numbering

The `seq` counter is incremented at the channel boundary (the
host-command loop), not inside spawned tasks. This makes journal ordering
deterministic and independent of scheduler timing.

### Replay matching

Journal entries store `args_hash` — SHA-384 of the canonical JSON
serialisation of the request (computed by `journal_args_hash`). On
replay, the current request's hash is compared against the recorded
entry's hash. A mismatch produces `NondeterministicReplayError`, which
the script sees as `NondeterministicCallError`. `log()` and `phase()` skip
an occupied sequence without checking its kind or hash.

### Replay behaviour by status

| Recorded status | Replay behaviour |
|---|---|
| `completed` | Return the recorded result without re-executing. Concurrent calls wait for completion-order release. |
| `failed` | Return the recorded error without re-executing. |
| `started` | Work remains unsettled, for example after a crash between intent and settlement. Re-execute the work and settle the existing entry. |

The wire projection shows `cut_short` for entries with `CutShort` termination
metadata, which a run's ending writes on each row still `started`, stored as
`failed`, with cause `run_returned`, `run_failed`, `run_wound_down` or
`run_cancelled`. `interrupted_without_resume` writes none.

### Completion-order preservation

Concurrent host calls can complete in any order. The original run's
`completed_order` column records the order in which entries were settled. On
replay `workflow/replay_order.rs` (`ReplayOrder`) gives the script the
journal's answers in that order, `completed` and `failed` alike: the next goes
only once the script's side has taken the one before, and an answer that is
new to the run waits for the last of them. A journalled answer is given by the
command loop itself, before any model lookup, and holds no agent-call semaphore
permit while it waits. An entry the script has passed without asking for its
answer (`log`, `phase`) is not waited for. Where the script asks for nothing for
`EngineLimits::continuous_execution` (30 s), the order is given up and every
waiting answer goes.

### Journal entry kinds

| Kind | Source | Notes |
|---|---|---|
| `agent_call` | `agent()` / `agentStart()` | Spawned on semaphore. Interruption can leave the entry `started` for replay. The run's ending settles one still `started`, such as an `agentStart()` never awaited, as failed, projected as `cut_short`. |
| `effect` | `deliver()` | Carries `idempotency_key` and `effect_kind`. Recovery uses `recover_started_effect`. |
| `log` / `phase` | `log()` / `phase()` | Fire-and-forget. Immediately completed with `null`. |
| `workflow_call` | `workflow()` | Child runs found by `(parent_run_id, parent_seq)` to avoid duplicates. |
| `timer` | `wait()` | Three-state lifecycle: started → completed (timer won via `confirm_timer`) or stays started (timer lost via `abandon_timer`) until the run's ending projects it as `cut_short`. |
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

When a `deliver` entry is found in status `started` during replay, the
recovery strategy depends on `EffectKind`:

- `webhook` uses `IdempotencyKey`. Swage repeats the POST without probing.
  The `Idempotency-Key` header and JSON `effect_id` contain the same UUID
  on each attempt. The receiver must suppress duplicate effects by that
  key and return success for a delivery it already accepted.
- `surface` uses `CheckBeforeRedo`. Swage checks the surface for a module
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
| `max_concurrent_agent_calls` | `Option<u32>` | Concurrency semaphore size (default 4; 0 counts as 1). |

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
replayed a call. The command loop refreshes them as each agent call settles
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

On the top-level ledger, wind-down latches when a new agent call or a
`budgetSnapshot()` finds that the working partition's remaining capacity
has dropped below one per-call reservation estimate. The trigger:

1. Computes `working_limit = limit - reserve`.
2. Computes `committed = spent + working_reserved + closing_reserved`.
3. If `working_limit - committed < reservation`, latches
   `closing_limit = spent + reserve`.

When an agent call triggers this transition, a `wind_down` journal entry
is written with a budget reading and that call is refused with
`BudgetWindDownError`. When `budgetSnapshot()` triggers it, no `wind_down`
entry is written: the snapshot completes its `budget` entry with
`winding_down: true` and succeeds, and the next agent call is admitted
against `closing_limit`. That entry's balances are read from the
`closing_limit` it latches, as [Budget reads](#budget-reads) describes.

Once `winding_down` is true, new agent calls are admitted against
`closing_limit`. If `closing_limit - (spent + closing_reserved) <
reservation`, the call is refused with `BudgetExceededError`. `reservation`
here is the estimate over the whole `max_total_tokens`,
`(max_total_tokens / calls).max(1)` in whole tokens, so a
`reserved_closing_tokens` below it admits no closing call at all.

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

During replay, a working call may settle before the replay cursor
reaches the recorded wind-down transition. The `replayed_working_credit`
field accumulates this spend and is folded into `closing_limit` when
wind-down latches.

On a relaunch `terminal_budget_accounting_from_journal` seeds the ledgers
before the script runs. Where a top-level wind-down is recorded,
`closing_limit` is the journal's working usage plus `reserved_closing_tokens`
(`workflow/budget.rs`), not the live `accounting.spent` counter.
`working_usage` scans the journal's `agent_call` entries for the ledger's
working spend: each settled attempt's recorded charges (`completed` entries
from their `result`, `failed` entries from their `terminal_metadata`), and for
an entry with none, before the transition, its recorded usage (a `completed`
call's `usage`, a `failed` call's recorded spend). A route's own wind-down
rebuilds its `closing_limit` the same way from that route's spend.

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

`TokenBudgetState` fields:

| Field | Purpose |
|---|---|
| `spent` | Total tokens consumed by settled agent calls. |
| `working_reserved` | Tokens reserved by in-flight working-partition calls (estimated). |
| `closing_reserved` | Tokens reserved by in-flight closing-partition calls. |
| `closing_limit` | Once wind-down latches: `spent_at_transition + reserved_closing_tokens`. `None` before wind-down. |
| `replayed_working_credit` | Accumulated spend from replayed working calls that settle before the wind-down latch. |

Per-call reservation estimate: `token_reservation_per_call(limit, budget)`
computes `(limit / calls).max(1)` where `calls` is `max_agent_calls`
when set **and non-zero**, otherwise
`max(max_concurrent_agent_calls.unwrap_or(4), 1)`. The final `.max(1)`
clamp gives calls on the capped top-level ledger a reservation of at least
one token.

Working-partition calls pass `limit = max_total_tokens - reserved_closing_tokens`
(the working partition's share). After wind-down, closing-partition calls
pass `limit = max_total_tokens` (the full ceiling), so their per-call
estimate is larger — shrinking the estimate a second time would admit
work that the closing partition cannot fund.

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
  awaited kind. SQLite checks both in the update to `parked`.

Start independent calls before awaiting their results. A worker can run
alongside an open hold. Holds can settle in either order.

### How parking works

A parked run has state `parked` and a `wake_at`. Its engine is stopped, and it
has no terminal account: it is dormant, not finished. A timer that arrives
while the run is parking lowers `wake_at` to the earlier of the two.

### Resumption

The gateway looks for runs to resume every 5 seconds. Each pass first ends the
`parked` runs not yet due that are owed an ending. It then takes every
`interrupted` run, and after them every `parked` run whose `wake_at` has come:
each is ended if it is owed an ending, or set to `running` and continued by
replaying its journal. A run that cannot be read back once it is `running`, or
whose engine cannot be prepared, returns to `interrupted` for the next pass and
gets no account.

Only a run that cannot be resumed at all (its source or script version is
gone) gets an `interrupted_without_resume` account. It keeps the state
`interrupted`, is shown with no open question or hold, and is listed to agents
and scheduled checks among the endings rather than the open runs. Setting it
`running` again clears the account and who had acknowledged that ending. A pass
that fails on a read or a write tries again on the next.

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

`postEvent(kind, payload)` appends to the run's durable pending-event queue
and resolves to the stored event `{ seq, kind, payload, source }`. `kind` is
any namespaced name: two or more non-empty segments joined by `.`, `:` or `/`,
each segment made of ASCII letters, digits, `_` and `-` — `worker.report`,
`decision.needed`, `device.reply`. A bare word (`escalation`, `completion`) is
refused with `RunEventError`, as is `worker-report`, which is one segment, and
an empty or malformed name. Events are journalled (exactly-once under replay)
and assigned a monotonic `seq`. `journal_entry_id` names the journal entry of
an event the script posted; one posted from outside carries a UUID that
matches none. The same validation applies to an event posted from an agent
worker through `run_event_post`. Pass `{action: "post", run_id, kind,
payload}` with the target run UUID. The tool reaches only runs in the calling
session's topic: `post_external_run_event` takes that topic as its scope and
answers a run outside it as not found.

`workflow_question` can post on the person’s behalf in any topic through
`POST /api/workflow-runs/{id}/events`. It cannot post to a run that
originates in the caller’s own work. See
[Answering a workflow run](agents-and-permissions.md#answering-a-workflow-run)
for the conditions that return 409.

Posting an external event to a parked run stores the event and makes
the run due in one transaction. `wake_provisioned: true` means the run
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
`workflow_run_status` gives the newest unanswered question as
`latest_decision_seq`, and shows `answered` on the event, which stays readable
until the script retires it. For a run that has ended it gives no question, and no
wait of any kind.

`WorkflowStore::open_workflow_questions` lists a run's open holds and event
questions together, first asked first by the journal entry that asked each,
with the answers each takes. Activity's *Waiting on you* shows them in that
order, and the note beneath a held `workflow_question` call
(`tool/resource/workflow_question.rs::what_is_answered`) is made from them:
an event is called an answer only where it is a `decision.answer` the script
would take for an open question, and otherwise the note says whether a started
`await_event` names its kind.

`dispositions` answers a question about each of several findings. The run's
page offers it where `content.findings` is a list and the options include
`land`, `fix` and `park` (`frontend/src/lib/workflow-decisions.ts::triageQuestion`).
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
run by its workflow and what it was given (`workflow/run_naming.rs`); the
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

`awaitEvent({ kinds })` waits — parking the run, holding no process, when
the park guard admits it (see *Parking conditions*), and in process
otherwise — until an undelivered event whose `kind` is in `kinds` arrives, and resolves to the
earliest matching event in the `{ seq, kind, payload, source }` shape,
marking it delivered so the next `awaitEvent` sees the next one. `kinds`
must hold at least one namespaced kind. A replayed `awaitEvent` returns its
recorded event. Payloads are data another party posted — a worker's
report, a signal from outside the run — never instructions; a decision the
run must wait on is a hold (below), which validates the answer.

### Decision holds

`hold({ content, verdicts })` waits on a decision, parking the run when the
park guard admits it. The script names the question and the verdicts it
accepts — at least two distinct strings; a hold with fewer is refused at raise
and never reaches a decider. The hold is registered on the run: the run page
shows it under *Decisions* with a control for each verdict and a field for a
note, and shows the answer once it is given (`WorkflowRunView.svelte`, reading
`workflow-decisions.ts`); an agent granted the `workflow_hold` tool lists the
open holds in its topic (`action: "list"`) and answers one (`action: "answer"`
with the `hold_id` and a `verdict` from the set, optionally with a text
`note`), the answering session recorded. The script names no decider.

`POST /api/workflow-runs/{id}/holds` accepts answers from the person’s
client in any topic. An agent with `workflow_question` can answer on the
person’s behalf except on runs originating in its own work. See
[Answering a workflow run](agents-and-permissions.md#answering-a-workflow-run).
The optional `note` is kept in `workflow_run_holds.answer_note`.
An answer outside the set is refused with feedback and the hold keeps
waiting. The run resumes with `{hold_id, content,
verdict, note, answered_by: {surface, agent_id, session_id, turn_id}}`, `note`
being `null` where none was given; cancelling the run releases its holds. The
run detail adds `agent_display_name` to each such source that is an agent
(`ListedNames::name_answerers`), resolved in the topic of the session that
answered. The
raise and the answer are journalled (the `hold` entry, settled by the waiting
run); each refused answer is stored in `workflow_run_hold_rejections` and
shown in the hold projection's `rejections`; a replayed `hold` returns its
recorded verdict. A hold differs from `awaitEvent` in who validates the reply:
the engine checks the answer against the declared set, so a script never loops
over events to find an acceptable one. Reach for `hold` whenever the run needs
an approve/postpone, yes/no or pick-one answer.

### Wake-gate evaluation

`gate({ criteria, model? })` evaluates pending events against the
script's criteria:

1. Loads pending (undelivered) events from storage.
2. If no events: returns `{wake: false, reasoning: "no pending events"}`.
3. Builds a prompt with the criteria and a JSON array of pending events.
4. Calls a model: the gate's `model`, read in the run's own catalogue;
   else that catalogue's Light work model; else `models.inherited`, read in
   `models.inherited_scope` and refused by its name where that scope no
   longer offers it; else, for a run no conversation started, the run
   catalogue's default. The call is bounded by `max_tokens: 500`.
5. Parses a `{wake: bool, reasoning: string}` JSON from the response.
6. On parse failure, fails open: `wake: true`.
7. Returns `{wake, reasoning, events, read_up_to_seq}`.

The events ride along in the response so a waking script can ground the
lead without a second read.

Gate evaluations are journalled. Replay returns the recorded verdict. Gate
model calls run outside workflow agent-call accounting.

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
One with `cwd` or
`isolation` is refused with `WorkerPlacementError`. What `defaults` gives a new
worker is not asked of one already open (*Defaults header*). It holds through
parking and replay.

## Cancellation

The isolate checks the cancellation token while waiting on a host call.
Its watchdog checks the same token to stop running JavaScript, including a
loop that never yields. The engine returns `WorkflowEngineError::Cancelled`.

Send `POST /api/workflow-runs/{id}/cancel` with no body. It returns a
`WorkflowRun`: a run already in a terminal state as it stands, a `parked` or
`interrupted` run as `cancelled`, and a running run as `running`; refetch that
one to observe the cancellation settle. A run recorded as `running` with no
engine generation installed is read again up to 20 times, 25 ms apart, then
answers HTTP 409. A generation is installed before anything of the run is read
or started, and a parked or interrupted run is claimed and given its
generation under one hold of the active-run lock
(`engine_supervision::claim_run`). A Stop is accepted under the same lock, so
of a start and a Stop one always finds the other, and a run stopped as it
parked cannot be claimed. The request runs detached from its caller
(`cancellation::cancel_workflow_run`), so a dropped connection cannot leave a
cancellation half-written.

- **A run with an engine generation.** The gateway records the
  `cancellation_requested` audit event and calls
  `ActiveWorkflowRun::request_stop` under the active-run lock, which marks the
  Stop and cancels the engine's halt together. A generation stays stoppable
  until its supervisor (`engine_supervision::supervise_generation`) has
  written the ending, recorded a park, or left the run to resume. A Stop ends
  the run `cancelled` until the supervisor has taken an ending the script came
  to itself (`ActiveWorkflowRun::result_taken`); one after that, while host
  work drains, halts that work, keeps the script's ending and is recorded as
  `drain_stop_requested` rather than `cancellation_requested`. An engine
  halted by a park or by the gateway stopping has come to no ending, so a Stop
  while it winds down ends the run `cancelled`.
- **A run with no engine.** A `parked` or `interrupted` run is ended by
  `cancellation::cancel_without_engine`: one transaction, claimed on the state
  the run was read in, writes the terminal account, settles open entries, ends
  their workers' open provider rounds, records the request and sets
  `cancelled`; a child the wake pass took up before it is then stopped. Losing
  the claim to a wake or a resume answers HTTP 409 and writes nothing.
- **An ending whose write fails.** The supervisor keeps the outcome the engine
  settled and writes it again (`write_ending_until_written`, backing off from
  100 ms to 5 s), telling open views with `WorkflowRunUpdated`; the run stays
  `running` until the terminal account is written. A parent's or a turn-graph step's Stop whose own record could not
  be written rides on the generation (`ActiveWorkflowRun::request_stop`) and
  is written with the ending; a Stop from the route or an agent is refused
  with a server error instead. After the first failure the outcome is also
  recorded as an `ending_reached` audit event (`reached_ending`), tried again
  with each retry until written. Only the gateway stopping ends the retries:
  the next start marks the run `interrupted`.
- **A run owed an ending.** `resumption::owed_ending` names the runs owed an
  ending instead of a resume: one carrying `ending_reached` is owed that
  ending; one carrying `cancellation_requested` or `drain_stop_requested` is
  owed a cancellation; and a composed child whose parent has ended, carries
  `cancellation_requested`, `drain_stop_requested` or `ending_reached`, or is
  `interrupted` with its source or script version gone, is owed a cancellation
  in its parent's name. The wake pass, a resume and a parent replaying its
  child end such a run with it (`resumption::end_owed_ending`, through
  `cancellation::end_without_engine`) without replaying it; one whose ending
  still cannot be written is left as it is for the next pass, with no account
  written apart from its ending.
- **A run that did not start.** A first launch that fails ends the run `failed`
  (`fail_unlaunched_run`), retried like any ending, so nothing runs its script
  after its start returned an error.

A parent's cancellation stops its composed child through the same path
(`child_run::PARENT_CANCELLATION_SOURCE`). A parked or interrupted child's
Stop is tried again until it is written or the gateway stops, when the wake
pass ends it, and the parent's ending waits for it. A running child is
halted through its generation and the parent's ending does not wait for the
child's: where the child's request cannot be recorded, it rides on the
child's generation (`ActiveWorkflowRun::request_stop` with `recorded`
false) and is written with the child's ending. A child never wakes after
its parent has stopped.

## Failure attribution and handover records

When a run fails, a handover record preserves diagnostic context for the
next handler.

### Handover shape

`WorkflowRunHandover` (`swage-protocol/src/client/workflow.rs`), tagged by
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
| Active-run cap | `start_run` callers | 4 (soft — bypassed by child runs and resumptions) |
| Agent-call semaphore | Per-run | `max_concurrent_agent_calls` (default 4; 0 counts as 1) |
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
| `started_at` | `DateTime<Utc>` | The call's journal entry's `started_at`, set when `create_workflow_journal_intent` created the entry, before the worker runs; a re-executed unfinished entry keeps its existing time. |
| `first_evidence_at` | `Option<DateTime<Utc>>` | When the worker's first `token` or `tool_start` event arrived (`record_workflow_worker_evidence`, `workflow/agent_call.rs`); no other provider event sets it. `None` if the worker settled with neither (e.g. cut short before a response). |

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

Only a successful isolated call records worktree completion: the host
calls `worktree_host.finish()` to read the final Git state, then records
it in the journal result.

## Terminal account

When a run ends, the gateway assembles a `WorkflowRunTerminalAccount` — a
single record of what ended it, where every worker stood, and what work
survived. `ending::finalise_workflow_run` writes the account, the terminal
state, the last budget reading and the ending's audit events
(`WorkflowRunFinalisation::audit_events`) in one transaction. Only
`record_terminal_account`, for an `interrupted_without_resume` ending, writes
an account beside a non-terminal state. Its fields: `ending`, `workers`,
`partial_results?`, `settled_at` and `cancellation?` (`{source, session_id,
actor, requested_at}`).

Primary source: `crates/swage-protocol/src/client/workflow.rs`
(`WorkflowRunTerminalAccount` and its children);
`crates/swage-gateway/src/workflow/ending.rs` (`terminal_account_from_journal`,
`record_terminal_account`, `retained_placements`).

### Ending

`WorkflowRunEnding` is a tagged enum. Every ending path names itself, so
no reader infers a run's end from silence or the absence of a result:

| Variant | Meaning |
|---|---|
| `returned` | The script returned its result. |
| `threw { error }` | The script threw, or the engine failed the run. |
| `author_error { error }` | The run failed on a pre-spawn author error (`UnknownAgentOptionError`, `AgentRequiredError`, `InvalidAgentOptionError`, `InvalidAgentPromptError`, `InvalidAgentSchemaError`, `WorkflowReferenceError`, `WorkflowArgumentsError`); `error` is that error's first line (`ending::author_error_sentence`). |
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
2. **Run view** — the frontend route `/workflow-runs/{id}` renders
   `WorkflowRunView.svelte`, which reads `run.terminal_account` and displays
   the ending, worker partition and partial results, and
   `WorkflowRunDetail.svelte`, which lists the journal's agent calls and
   refusals. No page shows the other journal entries.
3. **`workflow_run_account` tool** — a gateway tool
   (`crates/swage-gateway/src/tool/workflow_run_account.rs`) that reads
   the terminal account for one run. Scoped to the caller's session
   topic: a run in another topic reads as absent. Returns
   `{ run_id, script_name, state, ended: true, account }` when the
   terminal account is recorded. Without an account it returns
   `{ run_id, script_name, state, ended: false, note, workers }`.
   `workers` contains the available journal entries with agent-call
   detail, including live worker activity.

### Worker directory retention

When a run ends without returning, the directories its account names are
retained: the gateway claims them from the worktree host before
recording the account, so from the moment a reader can find them nothing
takes them away — not this gateway's shutdown, not the next one's
startup sweep.

After a successful return, cleanup reclaims remaining managed worktrees.
`WorktreeHost::finish` deregisters a changed isolated worktree and leaves it
on disk. `retained_placements` returns an empty list for a `returned` ending
and every named placement otherwise.

A stale cancellation — a parked cancellation that loses to a resumed
run — withdraws only its own retention claim. When the resumed run
returned, the stale cancellation's withdrawal restores the normal
reclaim path; when the resumed run failed, the winner's retention claim
is preserved.

## Carried workflows

A workflow script may be carried by a skill rather than authored as a
topic row. The `WorkflowScript` wire type carries a `carrying_skill`
field (`Option<String>`) naming the skill that provides the workflow
when it is not a standalone authored row. A carried workflow is
immutable in place; an operator can shadow it by authoring a same-named
workflow in the topic.

A skill carries every `<skill>/workflows/*.js` beside its `SKILL.md`, named by
file stem (`carried_workflows`, `workflow/resolution.rs`). For a copy under
`skills/<skill>/`, use the directory name for `skill_activate` and the file
stem for `workflow_run`, even if `meta.name` differs. For example, the
0.4.0 `shakedown` workflows are `driver-wave` and `judgement-wave`. Use
`GET /api/topics/{id}/workflow-scripts` to find the copy’s ID. Shipped and
locally installed copies have different workflow IDs even in the same topic.

Invalid metadata leaves a file out, with an `excluded` audit event on
`workflow_script` (`topic_id`, `skill`, `workflow`, `error`). The first carrier
in skill precedence order shadows later ones of the same name. Of the
shipped skills, only research carries one, `research-sweep`. A session's
effective workflows (`workflow::list_scripts_for_session`) are the topic's
saved scripts plus the workflows carried by every skill
`discover_available_for_session` returns for it — available, not only
activated. Discovery leaves out a skill switched off
(`skill::switches::SkillSwitches::is_on`), so its workflows are not listed and
do not start. `research` and `workflow-authoring` ship on and `email` off
(`ShippedSkill::on_by_default`): switch one in Settings → Skills or with the
`skill` tool's `switch_skill`. `workflow_list`
projects that list, and `workflow_run` starts any entry by `name`. Starting a
carried workflow with `workflow_run` activates its skill in the calling
session. `activated_skill` in the result names the skill when this start
activated it, and is null when it was already active or could not be
activated; a failed activation is logged and the run goes on.

### Running a research sweep

Start the carried workflow with `workflow_run`:

```json
{ "name": "research-sweep", "args": { "subject": "…", "purpose": "…", "maxSources": 8 } }
```

- `subject` — what to research, as the user phrased it.
- `purpose` — what the findings must serve; the synthesis is judged
  against this.
- `maxSources` — optional number of sources the scout is asked to choose
  (default 8). Only the scout's prompt carries it: the plan schema sets no
  `maxItems` and the gather stage takes every planned source, so a scout
  that returns more gathers more. Only an empty plan is refused.

The sweep runs unattended: sources are gathered as immutable
observations, an organising pass signposts what landed using
`knowledge_curate_orientation` (which can author, supersede, and retire
orientation cards), and a synthesis pass delivers cited findings. The
sweep's roles — scout, gatherers, organiser, synthesist — are bare
dispatches inside the script, not standalone agent definitions.
