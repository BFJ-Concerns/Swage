---
description: How Swage runs workflow scripts — lifecycle, journalling, budget management (including per-route), run detail, terminal account (how a run ended, worker standings, partial results), durable parking, and failure handling
---

# Workflow engine

A workflow is a JavaScript script that plans a piece of agent work and runs
it: which agents to call, in what order, in parallel or not, with what
budget, and what to return. Start one from a topic with inline source or a
saved script (see [Starting a first run](#starting-a-first-run)), follow it
on the **Activity** page, and read what it did on its run page
(`/workflow-runs/{id}`) or from `GET /api/workflow-runs/{id}`.

Under *Running*, **Activity** lists the runs whose scripts are running, in the
order they started, each with what it was given (its `args`, in a line) and
when it started, so two runs of one workflow can be told apart. Its workers
are listed under it, each by the `label` its call gave it, or by its latest
message where the call gave none. Open a worker to read its reasoning, calls
and text as it writes them.

A run that has asked a question is under *Waiting on you*, with what it asks
and a way to its page to answer it. Where it has asked several, they are
listed first asked first. The row names the agent that started the run, and
links to the parent run if another run started it. Answering one question
can let work continue. If other questions are open, the run stays under
*Waiting on you* until the last one closes or the run ends. For a
[decision sent as an event](#run-events-and-the-wake-gate), the question
stays open until the script reads a valid answer.

A parked run with no open questions, such as one waiting on a timer,
appears under *Waiting workflows*. A run interrupted by a gateway stop
with no open questions appears there as *Interrupted* until it resumes.

Swage records every call a script makes to the outside world in the run's
journal, so a run that the gateway stopped part-way picks up where it left
off when it resumes, without repeating finished work. The live budget
reads are the exception; see [Budget reads](#budget-reads).

When your agent starts a run, its card in the conversation follows its
progress. **Stop** ends the reply and leaves the run going. A notice in the
conversation then says that the run was still in progress, with **Cancel run**
beside it to end the run too. If the agent goes on without waiting for the run
to finish, a message with a link to the run appears when it ends, even while
the agent is still replying. It does not start another reply. The run page
names the model that answered each worker call where Swage recorded one.

While a run is still going, its page lists its workers under *Workers so
far*, each with what it has returned, so that you can read a worker's
findings before you answer a question about them.

## Run lifecycle

A run progresses through these states:

| State | Meaning |
|-------|---------|
| `running` | The script is executing or replaying. |
| `completed` | The script returned a value. |
| `failed` | The script threw an error. A handover record preserves diagnostic context. |
| `cancelled` | An external cancellation stopped the run. |
| `interrupted` | The gateway tries to resume the run automatically. If the [terminal account](#terminal-account) reports `interrupted_without_resume`, read `run.terminal_account.ending.reason`. Restarting alone will not help. |
| `parked` | The engine has stopped while the run waits. A timer, an event or an answer can wake it. Several waits can be open together. See [Durable run parking](#durable-run-parking), [Waiting for an event](#waiting-for-an-event) and [Decision holds](#decision-holds). |

Start a run over HTTP with inline source (`POST
/api/topics/{id}/workflow-runs`) or a saved script (`POST
/api/workflow-scripts/{id}/runs`). An agent can start one, and so can a [turn
graph](interfaces-and-tooling.md#the-turn-graph) that has a saved workflow as
its succession slot or as a step beside another slot. These paths check the
budget, are refused while four runs are already active, and record the run
before it starts. Composed child runs and resumed runs are not held to that
limit, and starts that arrive together can all pass the check, so more than
four runs can be active. Nothing stops the extra runs: the count falls only as
runs park or end, and until it is below four again new starts are refused.

Interrupted runs replay their journal on resume. A completed run exposes
its output; a failed run exposes its error and handover.

### Starting a first run

This example uses `curl` and `jq` on the gateway's machine at the default
address. From another machine, send the gateway's token too (see
[Pairing beyond loopback](interfaces-and-tooling.md#pairing-beyond-loopback)).
It selects General from the topic listing. For another topic, use its
`id` from the response's `topics` array instead.

```sh
topic_id=$(curl -fsS http://127.0.0.1:3000/api/topics | jq -er '.general.id') &&
curl -fsS -X POST "http://127.0.0.1:3000/api/topics/${topic_id}/workflow-runs" \
  -H 'Content-Type: application/json' \
  -d '{"source": "export const meta = { name: \"hello\" };\nreturn { greeting: `hello ${args.who}` };", "args": {"who": "world"}}'
```

The response is the new run, with its `id`. Read `run.state`,
`run.final_output` and `run.terminal_account` from the response to `GET
/api/workflow-runs/<run-id>`, or open `/workflow-runs/<run-id>` in the web UI.
To keep a script, save it with `POST /api/topics/<topic-id>/workflow-scripts`
(`name`, `description`, `source`); the response carries the script's `id`. The
name takes up to 64 letters, digits, `-` and `_`, and must be new to the
topic. Start it with `POST /api/workflow-scripts/<script-id>/runs` and a body
of `{ "args": … }`.

## Scripts

Each workflow runs in its own V8 isolate. Scripts use the workflow API to wait
on timers and obtain external values. The script has no clock: `Date`, `Intl`
and `Temporal` are not defined, so give it the time in `args` where it needs
one. `Math.random` and host-locale methods such as `toLocaleString()` throw
`NondeterministicCallError`. Replay uses the journal to repeat the same
sequence of host calls.

The isolate limits its heap, its fixed-length buffers and its uninterrupted
execution time. The heap and the combined backing stores of all live buffers
each have a 64 MiB ceiling. Typed arrays and data views use those same backing
stores. Resizable buffers are unavailable. To grow a buffer within the
ceiling, allocate a new fixed-length buffer and copy the data into it.
A script can execute for up to 30 seconds without yielding. Time spent
waiting for a host call does not count towards that limit.

Reaching a limit stops the script and fails the run. The audit trail records
`heap_limit`, `buffer_limit` or `time_limit` as the reason in an
`engine_terminated` event.

A script may open with a `export const meta = { ... };` header declaring
portable metadata: `name`, `description`, `task` (an opaque identity for
grouping runs of the same task), and `argumentSchema` (a JSON Schema for
validating arguments). The values are read as JSON, so write strings in double
quotes. A `name`, `description` or `task` in single quotes is ignored, and an
`argumentSchema` that is not strict JSON is refused. The gateway checks the
declared schema before starting a run, including inline runs, child calls and
workflows a turn graph runs. The engine runs the script body with the original
arguments.

When saving by name, a script's `meta.name` takes precedence over the name
supplied with the draft, and the header's `description` over the supplied
description. An update keeps the stored workflow's name. It reads the
header only when it carries new source: then the header's `description`
takes precedence over a description supplied with it; an update that
carries a description alone sets that description.

Use `export const defaults = { ... };` at the start of a script to set
defaults for `agent()` and `agentStart()`. A value at the call overrides
the default, `undefined` inherits it and `null` clears it. A
[held worker](#held-workers) takes its creation settings when it opens
and inherits separate defaults for each turn. A call that
[continues an earlier worker](#worker-session-continuity) keeps the
settings fixed when that worker started.

### Choosing worker models

Declare the roles a workflow uses in `meta.modelRoles`, each with any of:

- `overrideFrom`: a JSON Pointer into the caller's arguments, where a run may
  name the role's model.
- `defaultModel`: the model the role takes where the run names none, for a
  workflow written for one installation's catalogue.
- `lightWork: true`: the role takes the
  [Light work model](interfaces-and-tooling.md#the-light-work-model), where
  one is chosen, when neither of those names a model.
- `when`: a JSON Schema selecting the runs that need the role.

A model the run or the role names must resolve, or the start is refused.
Catalogue keys take precedence over unique aliases. A role left without a
model runs where a call naming no model does: on the model its conversation
is on, or, in a run no conversation started, on the topic's Default.

For a script you keep, check `overrideFrom` before passing a model name.
For example, the `writer` role in a copy of 0.4.0’s `docs-update` reads
`/models/writer`, so put the model’s name in `args.models.writer`.
Swage’s only built-in workflow, [research-sweep](#running-a-research-sweep),
uses the conversation’s model, or the topic’s Default when started outside
a conversation. It takes no model choices in its arguments.

The gateway captures every applicable role before starting the script. Use
`workerModel(role)` to read its catalogue key, or `null` for a role left
without a model, including in a defaults header. `workerFamily(role)` reads
the vendor family (`claude`, `gpt` or `gemini`) of the model the role is set
up on as the run starts, or `null` where its name shows none. Both say what
the run started with, which is what a script can choose by before any worker
has run, such as an effort level. Neither says which model did the work: see
[Saying which model did the work](#saying-which-model-did-the-work).
The run records those keys separately from the original arguments and reuses
them on resume. Each child run captures its own applicable roles. If the
parent catches a role refusal, replay returns the recorded refusal even if
the model becomes available later.

A workflow a conversation starts, and a saved graph workflow, use the calling
conversation's catalogue for role resolution, and calls without a model run on
the model that conversation is on. A call whose agent or task names a model
runs on that model instead, and an agent whose definition marks its work light
runs on the [Light work model](interfaces-and-tooling.md#the-light-work-model)
where one is chosen. In a run no conversation started, such a call runs on the
topic's Default where the conversation's model would have served it: the
installation's, unless the topic's own configuration names another. A run a
conversation starts belongs to that conversation's topic, whichever topic the
workflow is saved in. Read the captured keys under `run.models` in the run
detail response, or under `metadata.models` in the `workflow_run` start event.

### Saying which model did the work

A role's model is what the run was set up with. The model that answers a call
can be another: a `fallbackModel` that stood in, or the conversation's own
model for a role given none. A script that reports what its workers ran on,
or claims that a second model family checked the first one's work, makes that
claim from the calls themselves.

Pass `role` in place of `model` to `agent()`, `agentStart()` or `session()`.
The call runs on that role's model, as `model: workerModel(role)` would, and
is counted as the role's work. Giving `role` and `model` together throws
`InvalidAgentOptionError`, as does a role this run does not have. A `role` in
the defaults header applies to every call that names neither a role nor a
model of its own. A held worker opened with a `role` counts each `send()` as
that role's work.

`roleWork(role)` returns what the role's calls have come to so far:

```js
{
  calls: 3,              // calls made as this role's work
  answered: 2,           // those that came back with an answer
  models: ["opus"],      // the distinct models that answered, by catalogue key
  families: ["claude"],  // their distinct families
  model: "opus",         // the one model, or null
  family: "claude",      // the one family, or null
}
```

A call that failed, or whose schema attempts ran out, is counted in `calls`
and not in `answered`. `model` is `null` where no call answered, more than
one model did, or one could not be named; `family` likewise, and where a
model that answered is of no known family. Read it once the work is done.

`familiesDiffer(a, b)` is `true` only where both sides answered, every answer
on both came from a model of a known family, and no family answered on both.
Each side is a role name, the `answeredBy` of a single call, or an array of
either. Use a role name to compare all the answers for a role. To check each
piece of work separately, compare the two calls’ `answeredBy` values for
that piece. This script returns the comparison as `cross_family`.

```js
const finder = agentStart(findPrompt, { role: "first", schema: findingSchema });
const finding = await finder.result;
const verifier = agentStart(verifyPrompt(finding), { role: "second", schema: verdictSchema });
const verdict = await verifier.result;
return { finding, verdict, cross_family: familiesDiffer(finder.answeredBy, verifier.answeredBy) };
```

`answeredBy` is `{ model, family }`: the catalogue key of the model that
answered and its family, either `null` where it is not known. It is on an
`agentStart()` handle once the call completes, on an `identity: true`
envelope, and on a held worker for its latest turn. It is `null` for a call
that failed or whose schema attempts ran out.

`isModelFamily(word)` says whether a string is the name of a family, for a
script that is told a family by its caller. Compare such a word only where
this is `true`: any other word would differ from every family.

The counts are kept in the script's own memory and written nowhere. A resumed
run executes the script again against the journalled reply to each call, so it
arrives at the same counts.

### Agent calls

Await `agent(prompt, options)` to get the agent's output. `agentStart(prompt, options)` dispatches a call
and returns a handle immediately. Await its `.result` promise to get the same
result as `agent()`. On success the handle sets `.done` and updates
`.session`, `.answeredBy` and `.workingDirectory` from the response.
`.workingDirectory` is the directory the child ran in, a worktree made for it
included. `wait({ watches, timerMs })` races a set of handles against a
journalled timer and reports the first handle to complete or the timer
when it fires first.

With a provider and default model configured, a bare call needs only a
prompt:

```js
return await agent("Summarise what this workflow does.");
```

Every option may be left out:

| Option | Type | Default | What it does |
|---|---|---|---|
| `agent` | agent id | none: a bare worker | Runs the call as this agent |
| `task` | task definition id | none | Gives the worker this task definition; refused when the call continues an earlier session |
| `model` | catalogue key or alias | see [Choosing worker models](#choosing-worker-models) | The model to run on |
| `role` | model role name | none | Runs the call on that role's model and counts it as the role's work; given in place of `model`. See [Saying which model did the work](#saying-which-model-did-the-work) |
| `fallbackModel` | catalogue key or alias | none | The model used when `model` cannot begin the call; see [Model fallback](#model-fallback) |
| `effort` | effort level | the effort recorded on the session it continues, else the model's default | Reasoning effort, from lowest to highest — `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max` |
| `minEffort` | effort level | none | Refuses the call where the model would serve less; see [Effort floor](#effort-floor) |
| `tools` | array of tool names | the worker's grants | Narrows the worker to these tools. It never adds one the worker was not granted, and a call that continues a session is refused if it gives another list |
| `skills` | array of skill names | none | Skills loaded before the worker starts |
| `cwd` | path | the worker's own | The worker's directory, inside the folders the run was granted |
| `isolation` | `"worktree"` | none | Runs the worker in a fresh git worktree of the repository `cwd` names, so `cwd` is needed too |
| `timeoutMs` | number | none | Time limit in milliseconds. A `fallbackModel` attempt gets the same limit afresh |
| `schema` | JSON Schema | none | The answer must validate against it; see [Structured output extraction](#structured-output-extraction) |
| `maxAttempts` | number | `3` | Attempts at a valid answer, the first included |
| `label` | string | none | Name shown in the run detail |
| `phase` | string | none | Groups calls in the journal and the run detail |
| `identity` | boolean | `false` | Returns `{ label, phase, output, failure, answeredBy }` in place of the answer, so that a failed worker inside `parallel()` or `pipeline()` still says which call it was |
| `session` | an earlier handle's `.session` | none | Continues that worker's conversation |
| `worker` | held worker id | none | Names the [held worker](#held-workers) the turn belongs to. `send()` sets it for you, so a script has no need to |
| `elements` | array of names | every element found | Loads only these context elements |
| `variables` | object of strings | none | Template variables for this call |
| `assembly` | string | the configured one | The context assembly to use, by name |

Any other option throws `UnknownAgentOptionError` before a worker starts,
unless its value is `undefined`: an option left `undefined` counts as not
given.

### Held workers

Use `session()` when several stages should return to the same worker and keep
its accumulated conversation. Creation fixes the worker's agent, tools,
skills, model or role, effort, working directory, isolation, and the
`elements`, `variables` and `assembly` its context is made of. Pass `null` for
one the script's `defaults` set and the worker should not have. The model and effort
are resolved when the worker opens, so a later settings change cannot move the
conversation to another route. Per-turn controls remain separate:

```js
const reviewer = await session();
await send(reviewer, "Inspect the evidence.");

const reading = await staleness(reviewer);
if (reading.stale !== true) {
  await send(reviewer, "Now assess the conclusion.", { maxAttempts: 2 });
}
await close(reviewer);
```

A worker opened with a `task` keeps it for every send: each turn runs under
the task's instructions, permissions and output schema as they then stand, on
the model the worker opened on, or on the `fallbackModel` that served it.

Each turn inherits `schema`, `maxAttempts`, `timeoutMs`, `phase`,
`identity` and `minEffort` from the script’s `defaults`. You can pass
only `schema`, `maxAttempts`, `timeoutMs` and `label` directly to `send()`.
A turn label applies to that turn alone. Passing `phase`, `identity`
or `minEffort` directly raises `HeldWorkerError`.

Wait for each turn to finish before sending another. Swage checks the
worker’s permissions again on every turn, even though the requested tools
and skills stay fixed.

`staleness()` returns `{stale, idleMs, thresholdMs, route}`. It measures idle
time from the last completed turn against the worker route's threshold,
`worker_staleness_threshold_ms` on the provider's entry in `config.toml`,
which is unset by default. A `stale` value of `null` means the route has no
threshold, so the verdict is unknown rather than fresh. The reading is
journalled and therefore replays identically.

Call `close()` when the work is finished. Swage also closes open workers when
the run returns, throws, or is cancelled; parking retains them so the run can
resume. Repeated `close()` calls with the same worker object are harmless.

### Team discussions

A board belongs to one run. Its page shows the discussions, who follows
each one, and which posts reached the person's inbox or a worker's turn.
Opening a discussion subscribes its author. A reply or a visit leaves
subscriptions alone. Following starts with the next post, and leaving
stops future updates. A post already waiting still goes to its recipient.

A post can also name members, whether they follow the discussion or not.
Each is sent that post once and follows nothing new. Naming takes a choice
in the page's picker or an address in a tool's arguments. A name in the
words of a post, quoted or not, does nothing. A post can ask the members it
names for an answer, and the question stays open for each until they give
one. The answer goes where the question was asked and is sent to whoever
asked it, follower or not. The page and the tools show the asker whether each
recipient is still waiting, was sent the post, missed it or answered, with a
link to the answer.

The person and the workers can also write to one another in private. The
board shows such a message only to the two of them, and to an agent the
person lets read the board for them. The script cannot send or receive one.
The run's stored record keeps it with the rest.

A worker can still repeat a private message in its reply to the script,
whatever its prompt asks. So once a worker has sent or been sent one, its
replies are treated as though they might:

- **The script** gets every reply whole. Anything it returns, logs, throws
  or gives another worker is then open to whoever can read the run.
- **An agent reading the run** is told that the reply is withheld: `output`
  is null and `private_exchange` is `reply_withheld`. This holds for the
  journal, a worker's own entry and the partial results of a run that never
  returned, which `workflow_run` can itself return.
- **A worker on the other side** still gets the reply while the run goes on,
  as long as the worker that gave it had exchanged private messages with
  nobody else by then. Once a worker has written in private with two other
  members, no agent but the worker itself reads its later replies. When the
  run ends, all these replies are withheld from every agent.
- **The person** sees on the run's page that a reply may repeat messages they
  were not part of, and can open it. In the run's JSON, `private_exchange` is
  `reply_may_repeat`.

Replies the worker gave before its first private message stay as they were.
An event is not held back: a worker that repeats a private message in one it
posts to the run shows it to whoever can read the run. An agent allowed to read conversations can also find what a worker
wrote or was told in that worker's own conversation.

`openBoard({ workers, specialists, addressed_turns })` creates the empty board once. Each
entry of `workers` names a held worker by `worker_id` (its `workerId` from
`session()`), a distinct `address` and a `responsibility`. The person and the
script already have the addresses `operator` and `script`. A second job can
use the same addresses without sharing a single discussion.

`addressed_turns` says what happens when a post is sent by name to a worker
that has no turn under way. With `next_turn`, the default, it waits for
whatever turn the script gives that worker next. With `when_idle`, the run is
posted a `board.worker_due` event whose payload has the worker's `worker_id`,
and a parked run wakes for it. The script still gives the turn, under its
usual limits:

```js
for (;;) {
  const event = await awaitEvent({ kinds: ["board.worker_due", "work.done"] });
  if (event.kind === "work.done") break;
  await send(
    workers[event.payload.worker_id],
    "Deal on the board with what it has sent you. Reply here in a line, and repeat nothing sent to you in private.",
  );
}
```

Here `workers` maps each `workerId` to its worker. The reply to `send()` stays
in the run's journal, and the script may pass it on, so ask for private
messages to be kept out of it. A worker needs
`workflow_board_post`, and a model that can call tools, to answer. A question
to one without them is still sent and stays open. The page and the tools tell
whoever asks that no answer can come, going by the worker's settings at that
moment.

One event covers all that waits for a worker. If a turn the script had
already planned carries those posts first, the event is withdrawn. If a turn ends without
carrying them, as when it fails before reaching its model, the event is posted once
more. After that they wait for the worker's next turn, whatever it is given
for. A script that never waits for the event gives no extra turn.

`specialists` offers work that starts only when somebody asks for it. Each
has an `address`, a `responsibility` and a `run` function, which decides who
does the work, with what briefing, model, tools and limits:

```js
await openBoard({
  workers: [{ worker_id: editor.workerId, address: "editor", responsibility: "Edits the piece" }],
  specialists: [{
    address: "research",
    responsibility: "Finds sources and says what they support",
    run: async (request) => {
      const call = agentStart(`Research this for the team: ${request.task}`, {
        tools: ["web_search", "url_fetch"],
        timeoutMs: 600000,
        schema: {
          type: "object",
          required: ["summary", "findings"],
          properties: { summary: { type: "string" }, findings: { type: "string" } },
        },
      });
      return { ...await call.result, session: call.session };
    },
  }],
});
```

`request` has the `task`, the asker's address in `asked_by`, the post's
`body`, the discussion's `title`, and `run_id`, `discussion_id`, `post_id`
and `address`. `run` returns a short `summary`, which is posted as the answer
where the work was asked for, and optionally `findings`, Markdown kept with
that answer for anyone on the board to open. `session` names the worker the
answer came from. On the run's page the reply names that worker's call and when
it finished, and links to the worker's conversation. Where the call can't be
told, it names the agent alone. If `run` throws, the asker is told why.

The person chooses a specialist in the page's picker, which marks it as
starting new work, and a worker names it in `request_work`. Its name in the
words of a post starts nothing, and nobody can write to it in private. Every
reader sees whether the work is waiting, under way, answered or failed.
A function that hands straight over to an agent waits until the agent has
a place (`max_concurrent_agent_calls`). A function that does its own work
can show as working without ever starting an agent or a child workflow.
A specialist cannot spend the tokens the script reserved for closing.
If the working allowance runs out, the asker sees why the work failed.

Requests are served beside the script, several at once, under the run's own
budget and limit on agent calls. They wake a parked run. Work already answered
is not repeated when the run resumes; work under way when Swage stopped may
be done again, though it is answered once. `awaitEvent` does not take
`board.specialist_requested`, the event the board serves requests from.

When the script returns or the run is stopped, unfinished work ends and no more
starts. That includes the agents and child workflows a specialist began, and
any permission question one of its agents had asked. Agents the script started
itself and did not wait for still finish before the run ends. If Swage stops
in the meantime, the next start finishes those alone, starts nothing for a
specialist, and keeps what the script returned.

If Swage can't save a step of this, such as the reply, it tries again, and the
work itself is not repeated.

A script that wants the last answers calls `await specialistsFinished()`
before it returns. It resolves once every request on the board has its reply,
an answer or a failure, including one a worker made just as its turn ended. A
worker given a turn after that is sent the replies to what it asked for. Where
a reply can't come, as when the store goes on refusing it, the call throws
`BoardError` with the reason instead of resolving, so the script never takes
missing work for finished work. Call it from the script itself. Within a `run`
function it throws `BoardError`, since the function would be waiting for its
own reply. On a board without specialists it resolves at once.

`openDiscussion({ title, body, followers })` opens a discussion as the
script and returns `run_id`, `discussion_id` and `post_id`. The optional
`followers` array names the addresses to enrol and send the opening post
to. Resuming the run preserves any later changes of following. An invalid
address or a second board raises `BoardError`.

A member worker can read discussions and its own messages through
`workflow_inspect` with `workflow_board_read`, and participate through
`workflow_control` with `workflow_board_post`. A conversation agent needs the separately named
`workflow_board_read_for_person` or `workflow_board_post_for_person`
permission to act for the person. Changes in their place need their
approval each time. The post records who made it.

Posts reach a worker as a turn begins. Following a discussion never wakes a
parked run, and no post answers a decision. The run keeps its board for reading when work ends.

### Structured output extraction

When a call supplies `schema`, the worker's response is scanned for JSON
values — bare, inside a Markdown fence, or preceded by prose. Every
non-overlapping JSON value found in the text is validated against the schema
in source order, and the final schema-valid value wins. A model may reason
through provisional values before delivering its result, so the extractor
tolerates surrounding text and intermediate candidates rather than requiring
the response to be pure JSON. When no value passes validation after the
configured attempts (`maxAttempts`, counting the first), `await agent(...)`
and `await handle.result` both yield `null` by default. With `identity: true`,
they yield an envelope with `output: null`, a `failure` message and
`answeredBy: null`. Provider,
turn, budget and other call failures reject the promise.

### Model fallback

`agent()`, `agentStart()`, and `session()` accept `fallbackModel`, a catalogue
model id. For a held worker it is a creation-only option, fixed with the rest
of the worker's execution envelope. It is used only when the requested model
is unavailable or the provider refuses or fails it before any output or tool
call. `session()` is refused where either model is unavailable, so a held
worker's fallback serves only a failure on its first turn. Schema exhaustion
and later failures still return the established `null` result or throw. The
completed call record's `served_model` names the model that actually served
the call, and its `served_family` that model's family where it is known.
Continuation calls ignore `fallbackModel` and never make a fallback attempt. A
continued worker stays on the model it opened on, or on the fallback that
served it, whatever its task, its agent or the Default names by then. If that
model has since been switched off or removed, or its key now names another
model, the turn is refused by the model's name.

For fallback after a key refusal, choose a model on a different account.
Changing only the model still uses the refused key. Once a server refuses
a key, Swage holds back further requests with that key to that server
during the same turn, including the workflows it starts. For a workflow
started independently, this applies to each worker’s attempts separately.

### Effort floor

Use `minEffort` on `agent()` or `agentStart()` to set the lowest reasoning
effort you’ll accept. Choose from the same [levels as `effort`](#agent-calls).
The `model_list` tool shows which levels each model supports in
`effort_levels`.

If you get `EffortFloorError`, Swage has recorded the refusal without
sending a request to the provider. Check which of these reasons it gives.

- The effort the model would use falls below your minimum. This can happen
  if you ask for less or the model rounds an unsupported level down.
- Swage found no effort setting on the call or the session it continues,
  and no default on the model or in the provider’s listing.
- The model has no effort control, or it accepts only `off` and you
  requested another level. In the latter case, Swage leaves out the
  setting even if your minimum is `off`. To turn reasoning off, set
  both `effort` and `minEffort` to `"off"`.
- The model can only switch reasoning on or off, and your minimum is
  above `off`.

If `effort_levels` lists only `"off"`, look for
`effort_switches_reasoning: true`. That flag identifies an on/off switch.
Without it, the model accepts only `off`.

Swage checks the initial model only. If a `fallbackModel` takes over, it
can run below your minimum.

### Composition

`workflow(name, args)` calls a child workflow. Every run has it except a
child run, however the run was started, so there is nothing to switch on and
nesting stops after one level. Each child receives a copy of
the parent's budget settings and spends against its own ledger.
The call waits while the child runs, is parked or is waiting to resume.
It returns the child’s output on success. If the child fails, is cancelled
or is interrupted with a [terminal account](#terminal-account) saying it
can’t resume, the wait ends and the call raises `WorkflowCompositionError`.

### Delivering results

`deliver(payload, options)` sends text from the script to a webhook or to a
surface. A script can call it only where it was granted delivery targets;
elsewhere the function does not exist. Grant them in `delivery_grant` when
you save the script over HTTP (`POST /api/topics/<topic-id>/workflow-scripts`,
or the update of a saved script):

```json
{
  "name": "nightly-report",
  "description": "Send the nightly report.",
  "source": "const text = await agent('Write the report.');\nreturn await deliver({ content: text }, { target: 'reports' });",
  "delivery_grant": [
    { "name": "reports", "kind": "webhook", "url": "https://example.com/reports" }
  ]
}
```

A webhook target takes a `url` and an optional `secret_ref`, whose value is
sent as a bearer token. A `surface` target takes the `surface_id` of a
surface in the script's topic, and each delivery adds a document to it.
Without `target`, the first granted webhook is used. Inline runs, workflows
a skill carries and scripts an agent saved have no delivery.

A webhook receives `effect_id`, `content` and `metadata` as JSON, with the
same ID in an `Idempotency-Key` header. A run stopped during a delivery
sends it again when it resumes, with the same ID, so make the receiver
ignore an ID it has already handled. A surface needs no such care: Swage
looks for the delivered document first.

### Utilities

`parallel(thunks)` runs thunks concurrently; a thunk that throws collapses to
`null` rather than aborting the batch. `pipeline(items, ...stages)` chains
stages per item with no cross-item barrier — an item whose stage throws stops
there, as `null`, while others continue. Each stage is called as
`stage(previous, item, index)`, where `previous` is the item itself for the
first. A budget refusal or a mistake in the script's own code counts as
throwing too: the reason is in the run's log.

Author errors are the exception to that swallowing. An unknown agent option
(`UnknownAgentOptionError`), an empty `agent` (`AgentRequiredError`), an
invalid option value (`InvalidAgentOptionError`), an invalid prompt
(`InvalidAgentPromptError`), a schema that does not compile
(`InvalidAgentSchemaError`), an unresolvable `workflow()` reference
(`WorkflowReferenceError`), and `workflow()` arguments that are not JSON,
break the child's `argumentSchema` or name a model the child cannot use
(`WorkflowArgumentsError`) are all raised before the call spawns anything;
inside `parallel` or `pipeline` they propagate out and fail the run, so a
broken call is never reported as a failed worker slot.

## Journal and replay

The gateway stores a `started` intent before a journalled host call begins. It
settles the row as `completed` or `failed`. When a run finishes, fails or is cancelled,
the gateway marks open entries `failed` with the reason the work was cut
short. They appear as `cut_short` in the run detail. After a crash, replay
can pick up work whose entry is still `started`. If the gateway cannot
resume the run, those entries stay `started`.

### Replay matching

Replay normally compares the current request with the journal at the same
sequence. A mismatch throws `NondeterministicCallError`. Calls to `log()`
and `phase()` skip an occupied sequence without checking the message or
the recorded kind. Keep those calls in the same positions on replay.

### Completion-order preservation

Concurrent host calls can finish in any order. A script hears their answers one
at a time, each once it has gone as far as it can with the one before, and the
journal keeps that order. When a run is taken up again, its script hears what
the journal holds in the same order: results and errors, and timers that won
their `wait()`. Nothing new reaches it before the last of them. So a script
that branches on which answer came first, or on when one failed, takes the
same branch again. An answer waiting its turn takes no place among the
`max_concurrent_agent_calls`, so a run gets past any number of finished calls.

A script that takes another way than it first did may never ask for something
the journal holds. The run does not wait for that for ever: once the script has
asked for nothing for 30 seconds, whatever else it is waiting for reaches it.

### Timer journal entries

An armed timer has a `started` entry in the journal. It becomes `completed`
only if the timer wins its `wait()`; a timer that lost to a worker finishing
stays `started` until the gateway settles the entry as `cut_short`.

## Budget partitions

A run's token budget is carved into two partitions from a single
`max_total_tokens` ceiling:

- **Working partition** (`max_total_tokens - reserved_closing_tokens`): funds
  ordinary agent calls during the run's main work.
- **Closing partition** (`reserved_closing_tokens`): held back for agent calls
  after wind-down, so the script can still perform summary or clean-up work.

Set the budget in the `budget` field of the body that starts a run,
beside `args`, for inline source (`POST /api/topics/{id}/workflow-runs`,
which also carries `source`) or a saved script
(`POST /api/workflow-scripts/{id}/runs`):

```json
{
  "args": {},
  "budget": {
    "max_total_tokens": 400000,
    "reserved_closing_tokens": 40000,
    "max_agent_calls": 30,
    "max_concurrent_agent_calls": 4,
    "per_route": {
      "local": { "max_total_tokens": 200000, "reserved_closing_tokens": 20000 }
    }
  }
}
```

Every field may be left out. With no top-level `max_total_tokens`, calls
on routes without a `per_route` entry have no token ceiling, while a route
with one keeps its own; with no `max_agent_calls` it has no cap on the number of
agent calls; `max_concurrent_agent_calls` defaults to 4. A closing reserve
needs a ceiling beside it and may not exceed it, or the start is refused.
`per_route` keys name provider entries, as the next section describes.

### Per-route budgets

Token budgets can be partitioned by provider. A call's *route* is the provider
entry its model runs on. The `per_route` map in the budget gives each provider
entry it names a ceiling of its own (`max_total_tokens`) and, if you want one,
a closing reserve (`reserved_closing_tokens`).

A *ledger* is a running count of the tokens spent against one ceiling. Each
`per_route` entry has its own, and calls on every other route share one, the
top-level ledger, which counts against the budget's own `max_total_tokens`.

For an explicit route entry, admission checks settled spend against the
working limit (`max_total_tokens - reserved_closing_tokens`). If a call
finds the working limit reached and a closing reserve is configured, Swage
records wind-down and refuses that call with `BudgetWindDownError`. Later
calls on the route are checked against the closing limit.
`budgetSnapshot()` reports these route balances. Only an agent call can
start wind-down on an explicit route.

Each worker attempt is charged to the ledger and allowance that admitted
it. A route with its own budget uses that ledger. Other routes share the
top-level ledger. A re-dispatch on an already admitted route keeps that
admission and its working or closing allowance. A re-dispatch on another
route is checked against its ledger. Re-dispatching uses no additional
`max_agent_calls` slot.

Reported usage counts whether the attempt succeeds, fails or is cut
short. This includes tokens from replies rejected by an output schema and
from a successful turn whose completion could not be recorded. A worker
that sends no request costs zero. If a sent request reports no usage, the
ledger still adds known spend and counts the call once in
`usage_unavailable_calls`. Its balances become unknown. Once a
ledger cannot account for the whole spend it admitted, explicit route
ledgers and a capped top-level ledger refuse further admissions with
an `AgentCallError` whose message starts with `BudgetUsageUnavailableError:`.
An uncapped top-level ledger can still admit calls. Replay uses the same per-attempt charges.

A declared fallback is checked against its route and charged separately. If
its ledger refuses it, the workflow receives an `AgentCallError` with the
first provider's failure followed by the refusal. The refusal leaves wind-down
as it was. Where the requested model could not be tried at all, because it is
unknown or switched off, the fallback is admitted as the call itself would be,
so an exhausted ledger gives a budget error. A ledger with no closing reserve
refuses exhausted admissions with `BudgetExceededError`.

`budgetSnapshot()` returns balances for configured routes in its
`per_route` map. Each entry reports `spent`, `remaining`,
`closing_remaining`, and `usage_unavailable_calls`. The terminal budget record
at run completion stores the final reading and carries the same per-route
breakdown.

At run creation a `per_route` key must not be blank, and a route's
`reserved_closing_tokens` requires `max_total_tokens` on the same entry and
cannot exceed it. A key is not checked against the configured providers: a
key that names no provider entry is accepted and simply never matches a
call's route.

### Wind-down

Only a ledger with a closing reserve winds down. A ledger whose
`reserved_closing_tokens` is omitted or zero has no closing partition: it
never winds down, never raises `BudgetWindDownError` and never reports
`winding_down: true`. Once it is spent, each new agent call on it throws an
error whose `name` is `BudgetExceededError`, so a script working without a
reserve catches that error to wrap up. With a reserve, an agent call that
starts wind-down is refused with `BudgetWindDownError`, and
`BudgetExceededError` follows once what is left of the closing allowance
cannot fund another call. Where a `budgetSnapshot()` starts wind-down instead,
nothing is refused then, and `BudgetExceededError` is the first refusal.

On the top-level ledger, each new working-partition agent call reserves one
equal share of the working partition per declared `max_agent_calls`, or per
`max_concurrent_agent_calls` slot when no total call count is declared. The reservation is an admission
estimate; the call's actual token usage replaces it at settlement. After
wind-down, closing-partition calls use a larger estimate computed from the full
`max_total_tokens` ceiling rather than the working partition's share — shrinking
the estimate a second time would admit work the closing partition cannot fund.

A closing call runs only if that larger estimate fits in what is left of the
closing allowance. A reserve smaller than one estimate funds no closing
call: the first is refused with `BudgetExceededError`. Set
`reserved_closing_tokens` to at least one estimate: `max_total_tokens` divided
by `max_agent_calls`, or by `max_concurrent_agent_calls` (4 unless set, and 0
counts as 1) where you declare no total, rounded down but never below 1. A
`max_agent_calls` of 0 refuses every agent call, whatever the reserve.

Wind-down starts when a new agent call or `budgetSnapshot()` finds
less than one working reservation left. The closing limit starts at
the tokens already spent plus `reserved_closing_tokens`. If an agent
call triggers wind-down, the top-level `wind_down` journal entry shows
the reserve in `closing_remaining` and leaves `closing_limit` null.
If a snapshot triggers it, the snapshot succeeds and its `budget` entry
records `winding_down: true`.

After wind-down, each new agent call must fit within the closing
allowance or Swage refuses it with `BudgetExceededError`.

### In-flight working calls

Working-partition calls admitted before wind-down but settling after it do not
consume the closing allowance. Their actual token spend raises the
closing limit by the same amount.
Replay rebuilds the same closing limit from the journal.

### Budget reads

`budgetSnapshot()` returns a journalled reading —
`{spent, remaining, working_remaining, closing_remaining, winding_down,
per_route, usage_unavailable_calls}` — and is the only budget function safe
for branching, because replay returns the recorded reading. Its top-level
fields are the top-level ledger's. Each configured route's balances are in
`per_route`, which is empty when there are no explicit route budgets.

`budget.spent()` and `budget.remaining()` are live reads. `spent()` adds the
reported spend of the top-level ledger and every configured route.
`remaining()` gives the top-level ledger's unused allowance, the same figure
as the snapshot's `remaining`, and is `undefined` when there is no top-level
ceiling or that ledger's usage is unavailable. They are not journalled:
during replay they show the run's end-state values, so never branch on them.

The top-level `remaining` counts down to `max_total_tokens` until wind-down,
then to the closing limit, including on the snapshot that starts wind-down.
A configured route's `BudgetWindDownError` leaves it where it was.

A completed wind-down journal entry names the ledger that wound down:
`{"kind":"provider_route","provider_route":"…"}` for a configured route, and
`{"kind":"fallback"}` for the top-level ledger. That `fallback` has nothing to
do with `fallbackModel`.

## Durable run parking

Long timers park the run to disk rather than holding an engine thread open.
The threshold is one minute (`PARK_TIMER_THRESHOLD_MS = 60_000`); shorter
sleeps run in-process.

### Parking conditions

Swage can park a run on a long timer, a [decision hold](#decision-holds)
or an [event wait](#waiting-for-an-event). It checks all the waits
together. Every hold must still be open and no matching event can be
ready for any wait. The run detail’s `timer_wake_at` gives the timer’s
deadline if there is one.

The script must be idle. Swage keeps the engine running while a worker,
child workflow, gate or another timer is active, while commands are
queued, or while the script still has a result or error to pick up. That
includes results already saved when a run resumes. Once those are done, the
run parks on the waits that are left.

You can answer two holds in either order. To let a worker get on with
independent work while you decide, start both before waiting for either.

```js
const [choice, summary] = await Promise.all([
  hold({ content: "Include the appendix?", verdicts: ["yes", "no"] }),
  agent("Summarise the main report.")
]);
```

### The wake loop

Swage checks for interrupted runs and parked runs due to wake as soon as
the gateway starts, then waits five seconds between checks. It resumes
each run from its journal. If Swage already recorded an ending or a
cancellation, it finishes the run without replaying it, even if a
parked run’s wake time hasn’t arrived.

If Swage temporarily can’t read the script or its delivery permissions,
a run due to wake can still show as `parked`. If it reaches `running` but
can’t finish restarting, it can return to `interrupted`. Swage retries
on the next pass. If the run stays in either state, see
[Recovering a run](#recovering-a-run) or [Cancellation](#cancellation).

### Recovering a run

Check [how the run ended](#how-a-run-ended) first. If it says
**Interrupted without resume**, read the reason in the run’s account.
Restarting the gateway won’t restore a missing script or version.

To retry an interrupted run yourself, choose **Resume run** on its page
or send `POST /api/workflow-runs/{id}/resume` with no body. Work that
was in progress may run again. If the request returns HTTP 409, check
the run’s current state before trying again.

### Timer replay

A replayed timer entry still in status `started` re-arms with the remaining
wall-clock time: a four-hour sleep interrupted at hour three owes one hour on
resume, not four.

## Run events and the wake gate

A workflow script appends to its run's pending queue with
`postEvent(kind, payload)`. An agent worker with the `run_event_post` grant
uses `workflow_control` with `action: "post_event"`, the target run UUID in `run_id`, a `kind` and a JSON
`payload`. The run must be in the topic of the session that calls the tool: a
run in another topic is answered as not found, as a run that does not exist
is. An agent granted `workflow_question` can post to a run in any topic in
your place, except one its own work started; see [Configuration in
conversation](agents-and-permissions.md#configuration-in-conversation).

Event kinds are namespaced. Use two or more non-empty segments of ASCII
letters, digits, `_` and `-`, joined by `.`, `:` or `/` (for example,
`worker.report` or `decision.needed`). A bare word such as `completion`
is refused. Calls to the script's `postEvent()` are journalled for replay,
and the queue assigns events increasing sequence numbers.

Posting an event from outside a parked run makes it due to resume.
Swage saves the event and the wake time together, so a restart between
receipt and resumption won’t lose the wake time. Only a matching event
answers an [event wait](#waiting-for-an-event).

A script can ask for a decision by posting `decision.needed` with
`{ stage, nonce, content, options }` and waiting for a `decision.answer` event
carrying `{ nonce, verdict, note? }`. The run’s page shows the question
under **Decisions**, beside its holds, with a button for each option and a
place for a note, and posts the answer for you.
The page shows the whole question, including a structured restatement or
review. The script checks the answer itself. A supplied note must be text.
The page shows the answer as sent until the script has read it.

A question can also ask what to do about each of several findings. The page
offers that where the question’s `content` has a `findings` list and its
options include `land`, `fix` and `park`. For each finding you can choose one
of the following.

- **Fix** asks for it to be repaired.
- **Accept with a note** leaves it as it is, with your reason on record.
- **Contract question** says it can't be settled without a decision about what
  was asked for.

For every **Accept with a note**, give a reason beside that finding.
Until you do, you can’t send any answer, even **park**.

A **Contract question** rules out **land** and **fix**. Otherwise you can
choose **land** once you’ve accepted every severe finding with a note and
marked none **Fix**. To choose **fix**, mark at least one finding **Fix**.
That choice is unavailable once the run has used all its repair rounds.
The script decides what to do with the answer. If the question comes back,
the script may have logged a reason. Fetch `GET /api/workflow-runs/{id}`
and look in `journal` for entries with `kind` set to `log`. Read
`request.message` in each entry.

For events in any other form, post the event yourself or ask an agent.

### Wake-gate evaluation

`gate({ criteria, model? })` evaluates accumulated pending events against the
script's criteria to decide whether a parked or waiting lead should wake. A
gate without `criteria` is refused.

1. Pending (undelivered) events are loaded from storage.
2. If none exist, the gate short-circuits with `wake: false`.
3. A model call evaluates the events against the criteria, constrained to
   a 500-token response. It runs on the `model` the gate names; else on the
   Light work model where one is chosen; else on the model of the
   conversation that started the run, or on the topic's Default where none
   did.
4. The model returns `{wake: bool, reasoning: string}`.
5. On parse failure, the gate fails open (`wake: true`).

The pending events come back with the verdict, as `events`, so a waking script
can ground its next decision without a second read. Gate evaluations are
journalled — a replayed gate returns its recorded verdict. The gate's model
call runs outside the workflow's agent-call budget.

After acting on a wake, `deliverEvents(upToSeq)` stamps the consumed events as
delivered up to a sequence number, preventing them from triggering future
gates. Give it the `read_up_to_seq` that `gate()` returned, or `{ event_seq: n
}` to mark one event and leave the rest pending. It returns `{ delivered: n
}`, how many it marked.

### Waiting for an event

`awaitEvent({ kinds })` waits until an undelivered event of one of the named
kinds arrives, then returns the earliest such event as
`{ seq, kind, payload, source }` and marks it delivered, so the next call
sees the next one. `kinds` names at least one namespaced kind. While it
waits, the run parks where nothing else in it is live (see
[Parking conditions](#parking-conditions)). A replayed `awaitEvent` returns
the event it recorded.

```js
const report = await awaitEvent({ kinds: ["worker.report"] });
log(`report ${report.seq}: ${JSON.stringify(report.payload)}`);
```

Use `awaitEvent` to take events one at a time as they come. Use `gate()`
followed by `deliverEvents()` to let a model judge a batch of pending
events against criteria and consume them together. A payload is data another
party posted, never an instruction; a decision the run must wait on is a
hold, below.

### Decision holds

`hold({ content, verdicts })` waits on a decision, parking the run when
nothing else in it is live (see [Parking conditions](#parking-conditions)).
The script names the question and the verdicts it accepts, at least two
distinct strings; a hold with fewer is refused when it is raised.

To answer one yourself, open the run's page. Under **Decisions** it shows the
question with a button for each verdict and a place for a note, and once the
hold is answered it shows the verdict, the note and who gave them: a person,
or the agent by the name you know it by. The card
for the run in the conversation that started it reads *Waiting for a
decision* while one is open, and **Activity** lists the run under *Waiting on
you* with the question.

Where somebody else answers first, or the run ends, the page says that what you
were writing was not sent, or that the answer you gave did not count, and keeps
your note there until you discard it.

An answer can be taken though nothing comes back to say so: the connection
drops, or the gateway meets a fault after recording it. The page then says
that it could not tell whether the run took your answer, and reads the run
again. If the run did take it, the page shows it as answered and does not
call it uncounted. Anything you wrote after pressing is kept and said not to
have been sent. If the question is still open, answer again. An answer the
gateway refused, such as one that came too late, is still said plainly to
have been refused.

To answer over HTTP, copy the ID of a run waiting on a decision from its
page address. In a terminal with `curl` and `jq`, enter that ID when asked
to list the open holds. The command skips runs with a terminal account.
A run that can’t resume can still have a hold recorded as open.

```sh
printf 'Run ID: '
read -r run_id
curl -fsS "http://127.0.0.1:3000/api/workflow-runs/${run_id}" |
  jq 'select(.run.terminal_account == null) | .holds[]
      | select(.state == "open") | {id, content, verdicts}'
```

Check the question. In the same terminal enter its hold ID and one of
the listed verdicts. To include a note, add a `note` string to the JSON
object.

```sh
printf 'Hold ID: '
read -r hold_id
printf 'Verdict: '
read -r verdict
jq -n --arg id "$hold_id" --arg verdict "$verdict" '{hold_id: $id, verdict: $verdict}' |
  curl -fsS -X POST "http://127.0.0.1:3000/api/workflow-runs/${run_id}/holds" \
    -H 'Content-Type: application/json' --data-binary @-
```

An agent reads a question with `workflow_inspect` and gives
`workflow_control` the `action` `answer`, the `question_id`, one of the
offered verdicts as `verdict` and an optional text `note`. This works for
holds and questions asked by event alike. In the agent's own topic the
answer is its own.

An agent with `workflow_question` can answer in your place with
`for_person: true`, in any topic except on a run its own work started.
See [Tools outside the bundle](agents-and-permissions.md#tools-outside-the-bundle).
Each time, the question you see names the run and says what it asks.
For an event, it says that only where the run would take the event as the
answer. Otherwise it says whether the run is waiting for that kind, since
an event it is not waiting for is kept and may be taken later.

The script does not choose who answers, and an agent's answer is recorded with
the session it came from.

An answer outside the set is refused with feedback and the hold keeps waiting.
The run resumes with `{ hold_id, content, verdict, note, answered_by }`, where
`note` is what the answerer wrote beside the verdict and `null` where they
wrote nothing, and `answered_by` says who answered; cancelling the run
releases its holds. The raise and the answer are journalled, each refused
answer is kept on the hold's record with its feedback and source, and a
replayed `hold` returns its recorded verdict. With `awaitEvent` the script has
to judge the reply itself; with a hold the engine checks it against the
declared set.

## Worker session continuity

A later call can continue an earlier worker's conversation. Pass the `.session`
of a finished `agentStart()` handle as the `session` option of the next
`agent()` or `agentStart()` call:

```js
const draft = agentStart("Draft the summary.");
await draft.result;
return await agent("Shorten it to one paragraph.", { session: draft.session });
```

Use a session from this run. The worker keeps its model, so a continued
call can use a role only if the role has no model of its own. Swage
refuses a continued call that selects a model, supplies `cwd` or
`isolation`, or changes the original `tools` or `skills`. You can leave
those settings in the script’s `defaults`. They won’t override the
worker’s original choices.

You can continue a session after the run parks and resumes. To send a
worker several turns, use a [held worker](#held-workers).

## Cancellation

To cancel a run, use **Cancel run** on its row on the **Activity** page, under
*Waiting on you*, *Running* or *Waiting workflows*, or on the run's own page.
A client sends `POST /api/workflow-runs/{id}/cancel` with no body. What the
request returns depends on the run:

- A parked or interrupted run comes back already `cancelled`.
- A run still in progress comes back as `running`. To confirm, open the run's page
  (**View run** on Activity) or fetch `GET /api/workflow-runs/{id}` until its
  state is `completed`, `failed` or `cancelled`.
- A run that has already ended comes back as it ended, unchanged.

HTTP 409 means Swage couldn’t stop the run. It may have resumed or
woken while you were cancelling it, or Swage may have found no active
work to stop. Check the current state before sending another request.

### What cancellation stops

Cancelling stops the script and its outstanding work. A parked or interrupted
run ends as `cancelled` and won’t wake again. A run stopped while starting
or parking also ends as `cancelled`.

If the script has already returned or thrown an error while its workers
are finishing, **Cancel run** stops the workers and preserves the script’s
result or error. The audit trail records `drain_stop_requested`. The run’s
account shows which calls were cut short.

Cancelling a parent stops its child workflow too. The parent waits for a
parked or interrupted child to end. A running child may finish stopping
after its parent.

### If the ending takes time to appear

A run can still show as `running` while Swage retries saving the ending.
If the gateway restarts, it uses the outcome recorded in the audit event
`ending_reached` without running the script again. If no outcome was saved,
a recorded stop ends the run as `cancelled`. Otherwise Swage resumes from
the journal. A child won’t resume if its parent has stopped, ended or
can no longer resume. A run whose initial launch failed stays failed.

## Failure attribution and handover records

When a run fails, a handover record preserves diagnostic context so the next
handler — a retry, a human operator, or a monitoring system — can understand
what happened without re-reading the journal.

### Finding the failed call

Fetch `GET /api/workflow-runs/<run-id>`. The handover is `run.handover` in
the response, and `journal` lists the run's journal entries, each with its
`id` and `seq`. Where the handover names a `failed_call`, the entry whose
`id` is `failed_call.journal_entry_id` (and whose `seq` is
`failed_call.seq`) is the call that failed; its call detail (see
[Run detail](#run-detail)) gives the worker's dispatch, attempts and
settlement. The web UI's run page shows the handover under *Handover*, with a
link to the failed worker's conversation. The card for the run in the
conversation that started it reads *Failed*.

A failed run has ended and is not carried on from the call it failed in:
starting the workflow again does its work from the beginning. What its workers
finished stays on the run page, a text answer drawn as Markdown and a
structured one as its JSON. A run in the `interrupted` state is a different
case: the gateway stopped under it, and where the gateway has not relaunched
it by itself the run page offers **Resume run**, as does `POST
/api/workflow-runs/{id}/resume` with no body.

### The handover record

The full handover (`classification: "interrupted"`) contains:

- The failed call's journal entry ID, sequence, label, and error.
- Events delivered to the failed call (between the previous agent call and this
  one) and events still pending.
- The sequence number of the last journal entry a replay would repeat, giving
  the next handler a sense of how far the run progressed. The entry that
  records the run's final budget is not counted.

A run that failed on a pre-spawn author error is classified `author_error`,
carrying that error as its `failure`. Two degraded classifications cover
other cases where full attribution is not possible: `interrupted_unattributed` when no agent-call reference was
captured, and `reconstruction_failed` when the reference existed but the
journal read-back could not find the matching entry.

A `reconstruction_failed` handover still gives `failed_call.journal_entry_id`
and `failed_call.seq`, so the entry can be looked up by hand.

## Concurrency control

Three limits bound concurrent work:

- **Active runs**: a new run is refused while four are active (see [Run
  lifecycle](#run-lifecycle) for what is not held to it).
- **Concurrent agent calls**: a run has at most `max_concurrent_agent_calls`
  (4 unless set, and 0 counts as 1) under way at once; further calls wait
  their turn.
- **Total agent calls**: `max_agent_calls`, where set, caps the calls a run
  makes over its life.

## Run detail

A run's detail view returns every journal entry with full call-level
information. Each `agent_call` entry carries a call detail whose fields tell
the story of one worker from dispatch to settlement. A call refused before its
worker started has none of it: the entry is `failed` with the reason in
`error_message`, and the run page lists it under *Dispatch refusals*.

### Dispatch record

Swage records a dispatch before provider work begins for an admitted agent
call. A call refused before dispatch, for example by the effort floor,
has no dispatch record. The dispatch captures the prompt, agent definition,
requested model and effort, working directory and write access, and
the requested tool list after intersecting it with any inherited workflow
tool list. The worker's turn applies its own permission checks later. It also
shows each attempt that opened. The turn records its model, session, thread
and turn ID. It records an effort only when it resolves a control the model
accepts. If a crash interrupts a call and replay dispatches it again, the
journal keeps both attempts.

### Provider rounds

Each call detail carries the provider rounds its turn ran — the sequence of
requests to the model provider. Each round records its attempt number, round
number within the attempt, start and completion timestamps, and outcome. The
outcome distinguishes a response (with a count of tool calls — zero when the
model answered directly), a failure, an interruption (the request went out
but the attempt that made it stopped), and an outstanding request still
waiting for a response. A round the run's end interrupted has a completion
timestamp marking when that became true, not when a response arrived.

Provider rounds are absent on the live entry event (which fires as the entry
settles) but always present in the run detail.

### Usage

A call can carry known input and output token counts, a combined
`recorded_spend` count, or unavailable usage with a reason. A failed or
cut-short worker keeps the tokens its turns recorded, including a known
zero. If some attempts or rounds have unknown usage, `incomplete: true`
marks the recorded total as a lower bound. Both the live entry event and
the run detail carry the recorded spend.

The reason `provider_reported_no_usage` means the turn completed without token
counts from the provider. The reason `call_did_not_settle` means the call has
not completed: it is still running, as an `outstanding` termination says, or
it ended with no recorded usage.

### Termination

A call's termination records how the worker ended:

- **`outstanding`** — the worker is still working.
- **`settled`** — the worker completed successfully.
- **`failed`** — the worker's own work failed, with a message.
- **`cut_short`** — the run ended while this worker was still working. The
  cause names the circumstance: `run_cancelled`, `run_returned`, `run_failed`,
  or `run_wound_down`. An optional `detail` field carries the settling error
  written over the worker, when the terminal account has one to preserve.
- **`unsettled`** — an earlier attempt of the call ran, and starting it again
  was refused. The entry's `error_message` says why.

The run detail projects the journal status as `cut_short` when the entry
carries that termination.

### Liveness stamps

Each call detail carries liveness timestamps: `started_at` is when the call's
journal entry was created, before the worker started (a call run again after a
restart keeps its entry's time), and `first_evidence_at` marks when the worker
first streamed reply text or started a tool. `first_evidence_at` is absent
when the worker settled having done neither, as when it was cut short before a
response. The stamps are persisted at settlement and appear on the live run
surface during execution.

### Worktree completion

For a successfully completed isolated call, the call detail and journal
result carry the worktree's final Git state: `base_commit` (the commit the worktree
was cut from), `tip_commit` (HEAD when the worker settled), `changed` (whether
the worktree differs from the base: new commits, or uncommitted or untracked
files), and `removed` (whether the worktree was cleaned
up after settlement). Failed or timed-out calls have no final Git-state
record.

## Terminal account

When a run ends, the gateway assembles a terminal account — a single record
of what ended it, where every worker stood at that moment, and what completed
work survived. The gateway writes the account, the run's terminal state, its
last budget reading and the audit event naming the ending in one transaction,
so a reader finds all of them or none. The one exception is a run the gateway
could not resume after an interruption: its account says so while the run
keeps the state it was found in.

### How a run ended

Every ending path names itself, so no reader has to infer a run's end from
silence or the absence of a result:

- **Returned** — the script returned its result.
- **Threw** — the script threw an error, or the engine failed the run.
- **Author error** — the run failed on invalid workflow input refused before
  its worker spawned (one of the pre-spawn author errors above); the error's
  first line is kept.
- **Cancelled** — a person, an agent, a parent run, the deletion of its topic
  or the end of the turn graph step it served cancelled it. The account's
  `cancellation` says which, and when.
- **Wound down** — the working token allowance ran out and the run ended under
  wind-down rather than on its own terms.
- **Interrupted without resume** — the gateway died with the run in flight and
  the run could not be resumed; the reason says why.

### Where every worker stood

The account partitions every worker the run dispatched into exactly one of
four standings: **done** (settled successfully), **failed** (the worker's own
work failed), **cut short** (the run's ending stopped the worker while it was
still working), and **unsettled** (the run's end left no process alive to
settle it, or starting it again was refused). Each entry names the worker's
journal entry and position, and where they are known its label, its agent and
the directory it ran in. Only a worker that ran in an isolated worktree and
settled carries its final Git state, so a failed or timed-out worker has none;
its directory, kept on disk when the run did not return, is where to look for
its work.

### Partial results

A run that ended without its script returning, and from which some workers'
output was recovered, also carries partial results: the completed workers'
output, recoverable as work rather than the run's
result, with a reason saying what stopped the run from producing one. Each
partial result names the worker, its output, and its directory.

### Reading the account

Three places expose the terminal account:

1. **The run detail** — the `GET /api/workflow-runs/{id}` response carries the
   account on the run record.
2. **The run view** — the web UI route `/workflow-runs/{id}` shows the ending,
   where each worker stood, the partial results and each agent call. The rest
   of the journal, such as logs, timers and budget readings, is only in the
   run detail.
3. **The ending view** — `workflow_inspect` with `view: "ending"` reads the
   terminal account for one run in the caller's topic, or across topics
   with the `workflow` grant and `any_topic: true`. Useful after a run ends
   without returning, to find what survived and where.

### Worker directory retention

When a run ends without returning, the worker directories its account names
are kept, through a gateway restart too.
When a run returns successfully, the gateway cleans up its remaining managed
worktrees. A completed worker's changed isolated worktree stays on disk.

## Carried workflows

A workflow script can be carried by a skill instead of being authored as a
standalone row in a topic. In the workflow listing, a carried workflow's
`carrying_skill` field names the skill that provides it. Carried workflows are
immutable in place; an operator can shadow one by authoring a same-named
workflow in the topic.

A skill of your own carries each `.js` file directly in a `workflows`
directory beside its `SKILL.md`, under the file's name without `.js`. A file
whose header is invalid is left out, and the audit trail says why. Where two
skills carry a workflow of the same name, the skill that comes first in
precedence order supplies it.

Research carries `research-sweep`. If you kept a skill from 0.4.0, use the
file names to find its workflows.
For example, Shakedown’s `driver-wave.js` runs as `driver-wave`, even though
its header says `shakedown-driver-wave`. The copy has its own workflow ID.
If you start it by ID, look up the new one with
`GET /api/topics/{id}/workflow-scripts`.

A skill switched off in Settings → Skills carries no workflows until you
switch it on again. A session’s workflows are those saved in its topic
and those carried by the skills available to the session’s topic and agent.
The skills needn’t be active. An agent with the `workflow_list` grant can use
`workflow_scripts` with `action: "list"` to list the
workflows. With `workflow_run` it can start one by name even without
`workflow_list`. Swage then tries to activate the carrying skill in that
conversation.

### Running a research sweep

To run a research sweep, start the carried workflow by name:

```json
{ "name": "research-sweep", "args": { "subject": "…", "purpose": "…", "maxSources": 8 } }
```

- **`subject`** — what to research, as the user phrased it.
- **`purpose`** — what the findings must serve; the synthesis is judged
  against this, so it should carry the user's actual need.
- **`maxSources`** — optional number of sources the planning step is asked to
  choose (default 8). It is guidance to that step, not an enforced cap: the
  sweep tries every source the plan returns.

When the sweep succeeds, open the run’s page and look under **Result**.
Each finding includes a quotation and the ID of the source record. The
report also lists sources the sweep couldn’t gather and claims it left
out, with the reasons.

The sweep adds the sources it gathers to the topic’s knowledge base.
It can add, replace or retire orientation cards that tell you where to
look, and mark material as duplicated or superseded. The original source
records stay in the collection. If every source in the plan fails,
the run fails and its error lists those sources.
